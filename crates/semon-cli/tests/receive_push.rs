//! `semon push` against `semon receive`, both the real binary, on loopback:
//! a synthetic home with one Claude session and one Codex run is pushed,
//! redacted, into the receiver's directory, and `semon sessions --machines
//! DIR` then shows that machine and both its sessions; a rewrite is sent again with
//! `replace`; a copy lost on the receiver is recovered through a 409; and a
//! revoked token is refused with 401.

use std::{
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use serde_json::json;

const SECRET: &str = "sk-ant-api03-SECRETSECRETSECRETSECRETSECRET";
const LOG: &str = "claude/projects/-work-app/lane.jsonl";
const ROLLOUT: &str = "codex/sessions/2026/09/29/rollout-2026-09-29T10-00-00-cx.jsonl";

fn semon() -> Command {
    Command::new(env!("CARGO_BIN_EXE_semon"))
}

struct Fixture {
    root: PathBuf,
    receiver: Option<Child>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(mut child) = self.receiver.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "semon-receive-push-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let fixture = Self {
            root,
            receiver: None,
        };
        fixture.write("home/proc/locks", b"");
        fixture.write("home/proc/sys/kernel/hostname", b"laptop\n");
        fixture
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn write(&self, relative: &str, bytes: &[u8]) {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn append(&self, relative: &str, bytes: &[u8]) {
        use std::io::Write;
        fs::OpenOptions::new()
            .append(true)
            .open(self.path(relative))
            .unwrap()
            .write_all(bytes)
            .unwrap();
    }

    fn dir(&self) -> PathBuf {
        self.path("receiver")
    }

    /// Starts `semon receive` on a free loopback port and returns its URL.
    fn start_receiver(&mut self) -> String {
        self.start_receiver_with(&[])
    }

    fn start_receiver_with(&mut self, extra: &[&str]) -> String {
        let mut child = semon()
            .args(["receive", "--listen", "127.0.0.1:0", "--dir"])
            .arg(self.dir())
            .args(extra)
            .env("HOME", self.path("home"))
            .env("XDG_STATE_HOME", self.path("receiver-state"))
            .env("SEMON_PRICING_REFRESH", "off")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        self.receiver = Some(child);
        let (lines, received) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                eprintln!("[receiver] {line}");
                // Kept draining after the test stops listening, so the
                // receiver never blocks on stderr.
                let _ = lines.send(line);
            }
        });
        loop {
            let line = received
                .recv_timeout(Duration::from_secs(60))
                .expect("the receiver says where it listens");
            if let Some(rest) = line.strip_prefix("semon receive: listening on ") {
                return rest.split(',').next().unwrap().to_owned();
            }
        }
    }

    fn install_origin(&self, url: &str) {
        semon_push::simple_pair::Config {
            url: url.into(),
            token: fs::read_to_string(self.path("token")).unwrap(),
            machine_id: "machine-6754a9c1e83f27b4".into(),
        }
        .save_at(&self.path("config/semon/pair.json"))
        .unwrap();
    }

    fn push(&self, url: &str) -> Output {
        self.push_command(url).output().unwrap()
    }

    /// `semon push` from the synthetic home.
    fn push_command(&self, url: &str) -> Command {
        self.install_origin(url);
        let home = self.path("home");
        let mut command = semon();
        command
            .arg("push")
            .arg("--state")
            .arg(self.path("state/push.json"))
            .arg("--claude-home")
            .arg(home.join("claude"))
            .arg("--codex-home")
            .arg(home.join("codex"))
            .arg("--proc-root")
            .arg(home.join("proc"))
            .arg("--cache")
            .arg(self.path("state/index.json"))
            .env("HOME", &home)
            .env("SEMON_HOST_ID_PATH", self.path("home/machine-id"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_STATE_HOME", self.path("state"));
        command
    }

    /// `semon sessions --json --all --machines DIR --no-local`, with
    /// the reader's own homes and cache in the fixture.
    fn tree(&self) -> serde_json::Value {
        let viewer = self.path("viewer");
        let output = semon()
            .args(["sessions", "--json", "--all", "--no-local", "--machines"])
            .arg(self.dir())
            .arg("--claude-home")
            .arg(viewer.join("claude"))
            .arg("--codex-home")
            .arg(viewer.join("codex"))
            .arg("--proc-root")
            .arg(self.path("home/proc"))
            .arg("--cache")
            .arg(viewer.join("state/index.json"))
            .env("HOME", &viewer)
            .env("XDG_STATE_HOME", viewer.join("state"))
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_ok(&output, "the native tree over DIR");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn copy_path(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.dir()
            .join("machines/machine-6754a9c1e83f27b4")
            .join(relative)
    }

    /// The receiver's copy of a file under the home.
    fn copy(&self, relative: &str) -> Vec<u8> {
        fs::read(self.copy_path(relative)).unwrap_or_default()
    }

    /// The file under the home as a push sends it.
    fn redacted(&self, relative: &str) -> Vec<u8> {
        let mut bytes = fs::read(self.path("home").join(relative)).unwrap();
        semon_push::redact::redact(&mut bytes);
        bytes
    }
}

fn line(value: serde_json::Value) -> String {
    value.to_string() + "\n"
}

fn claude(text: &str) -> String {
    line(json!({
        "type": "user", "timestamp": "2026-09-29T10:00:00.000Z", "sessionId": "lane",
        "cwd": "/work/app", "message": {"role": "user", "content": text}
    }))
}

fn assistant(text: &str) -> String {
    line(json!({
        "type": "assistant", "timestamp": "2026-09-29T10:00:01.000Z", "sessionId": "lane",
        "cwd": "/work/app",
        "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}
    }))
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_ok(output: &Output, what: &str) {
    assert!(output.status.success(), "{what} failed: {}", stderr(output));
}

#[cfg(unix)]
fn private(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[cfg(not(unix))]
fn private(_path: &Path) {}

fn pair_fixture(dir: &Path) -> String {
    semon_push::simple_pair::initialize(dir).unwrap();
    let registry_path = dir.join("enrollment/registry.json");
    let mut registry: serde_json::Value =
        serde_json::from_slice(&fs::read(&registry_path).unwrap()).unwrap();
    let token = "paired-test-push-bearer".to_owned();
    use semon_push::credentials::Secret;
    registry["simple_pair"]["pending"] = serde_json::Value::Null;
    registry["machines"] = json!([{"id":"machine-6754a9c1e83f27b4","directory":"machine-6754a9c1e83f27b4","owner_name":null}]);
    registry["simple_pair"]["tokens"] = json!([{"credential_id":"b".repeat(64),"enrollment_id":"machine-6754a9c1e83f27b4","kind":"push","sha256":Secret::new(token.clone()).hash(),"generation":1,"valid_from":0,"valid_until":u64::MAX,"revoked_at":null}]);
    fs::write(registry_path, serde_json::to_vec(&registry).unwrap()).unwrap();
    token
}

#[test]
fn push_cli_syncs_historical_magpie_receipts_without_log_changes() {
    use semon_push::receiver::MAGPIE_CACHE_RECEIPTS_FILE;

    let mut fixture = Fixture::new();
    let token = pair_fixture(&fixture.dir());
    fixture.write("token", token.as_bytes());
    private(&fixture.path("token"));
    let url = fixture.start_receiver();
    let command = || {
        let mut command = fixture.push_command(&url);
        command
            .arg("--since")
            .arg("1d")
            .env("SEMON_MAGPIE_ROUTING_DIR", fixture.path("routing"));
        command
    };
    let receipt = "routing/2020-01-01.jsonl";
    fixture.write(
        receipt,
        br#"{"native_session":"fixture","response_id":"msg_first","cache_unknown":true,"body":"PRIVATE_FIXTURE_BODY","path":"/private/fixture"}"#,
    );
    assert_ok(&command().output().unwrap(), "first receipt push");
    let first = br#"{"version":1,"pairs":{"fixture":["msg_first"]}}"#;
    assert_eq!(fixture.copy(MAGPIE_CACHE_RECEIPTS_FILE), first);
    let route = "/v1/push/magpie-cache-receipts";
    assert!(
        http(&url, route, "", Some(std::str::from_utf8(first).unwrap()))
            .starts_with("HTTP/1.1 401")
    );
    let headers = format!("Authorization: Bearer {token}\r\n");
    let oversized = semon_sessions::MAGPIE_CACHE_RECEIPTS_MAX_BYTES + 1;
    // The server rejects the declared length before reading the body.
    let address = url.strip_prefix("http://").unwrap();
    let mut socket = std::net::TcpStream::connect(address).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    use std::io::{Read, Write};
    write!(
        socket,
        "POST {route} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n",
        oversized
    ).unwrap();
    let mut reply = String::new();
    socket.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 400"), "{reply}");

    fixture.write(
        receipt,
        br#"{"session":"fixture","responseId":"msg_second","usage":[{"cache_unknown":true}]}"#,
    );
    assert_ok(&command().output().unwrap(), "changed receipt push");
    assert_eq!(
        fixture.copy(MAGPIE_CACHE_RECEIPTS_FILE),
        br#"{"version":1,"pairs":{"fixture":["msg_second"]}}"#
    );
}

#[test]
fn push_cli_sends_t3_metadata_to_the_authenticated_size_limited_route() {
    use semon_push::{
        receiver::{MAX_BODY_BYTES, T3_TELEMETRY_FILE},
        wire::T3TelemetryPush,
    };
    use std::io::{Read, Write};

    let mut fixture = Fixture::new();
    let token = pair_fixture(&fixture.dir());
    fixture.write("token", token.as_bytes());
    private(&fixture.path("token"));
    let url = fixture.start_receiver();
    let path = fixture.path("home/t3.sqlite");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(include_str!(
            "../../../tests/fixtures/compatibility/t3-telemetry.sql"
        ))
        .unwrap();
    let pushed = fixture
        .push_command(&url)
        .arg("--t3-db")
        .arg(&path)
        .output()
        .unwrap();
    assert_ok(&pushed, "T3 telemetry push");
    let body = String::from_utf8(fixture.copy(T3_TELEMETRY_FILE)).unwrap();
    assert!(!body.contains("PRIVATE_FIXTURE_BODY"));
    let payload: T3TelemetryPush = serde_json::from_str(&body).unwrap();
    payload.validate().unwrap();
    assert!(!payload.snapshot.threads.is_empty());
    let facts: serde_json::Value = serde_json::from_slice(&fixture.copy("facts.json")).unwrap();
    assert!(facts.get("snapshot").is_none());
    assert!(facts.get("t3_telemetry").is_none());

    let route = "/v1/push/t3-telemetry";
    assert!(http(&url, route, "", Some(&body)).starts_with("HTTP/1.1 401"));
    let address = url.strip_prefix("http://").unwrap();
    let mut socket = std::net::TcpStream::connect(address).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    write!(
        socket,
        "POST {route} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n",
        MAX_BODY_BYTES + 1
    ).unwrap();
    socket.shutdown(std::net::Shutdown::Write).unwrap();
    let mut reply = String::new();
    socket.read_to_string(&mut reply).unwrap();
    assert!(reply.starts_with("HTTP/1.1 413"), "{reply}");
    assert_eq!(fixture.copy(T3_TELEMETRY_FILE), body.as_bytes());
}

#[test]
fn antigravity_cli_keeps_acknowledged_cursor_on_refusal_and_completes_a_live_run() {
    use semon_asi::{Clock, SystemClock, antigravity_telemetry::Timestamp};
    use semon_sessions::{ANTIGRAVITY_TELEMETRY_DB, ANTIGRAVITY_TELEMETRY_DIR};

    let mut fixture = Fixture::new();
    let token = pair_fixture(&fixture.dir());
    fixture.write("token", token.as_bytes());
    let url = fixture.start_receiver();
    let init = semon()
        .env("HOME", fixture.path("home"))
        .env("XDG_STATE_HOME", fixture.path("state"))
        .env("SEMON_PRICING_REFRESH", "off")
        .args(["analytics", "materialize", "--all", "--cache"])
        .arg(fixture.path("state/index.json"))
        .arg("--proc-root")
        .arg(fixture.path("home/proc"))
        .output()
        .unwrap();
    assert_ok(&init, "initialize origin analytics");

    let now = SystemClock.now_ms();
    let started = String::from(Timestamp::from_ms(now - 10_000));
    let ended = String::from(Timestamp::from_ms(now - 5_000));
    let t3 = fixture.path("home/t3.sqlite");
    let db = rusqlite::Connection::open(&t3).unwrap();
    db.execute_batch(include_str!(
        "../../../tests/fixtures/compatibility/t3-telemetry.sql"
    ))
    .unwrap();
    db.execute_batch(
        "ALTER TABLE orchestration_v2_projection_run_attempts ADD COLUMN status TEXT DEFAULT 'running';
         ALTER TABLE orchestration_v2_projection_run_attempts ADD COLUMN attempt_ordinal INTEGER DEFAULT 1;
         ALTER TABLE orchestration_v2_projection_run_attempts ADD COLUMN payload_json TEXT DEFAULT '{}';
         ALTER TABLE orchestration_v2_projection_provider_turns ADD COLUMN status TEXT DEFAULT 'completed';
         ALTER TABLE orchestration_v2_projection_provider_turns ADD COLUMN started_at TEXT;
         ALTER TABLE orchestration_v2_projection_provider_turns ADD COLUMN completed_at TEXT;
         UPDATE orchestration_v2_projection_provider_threads
         SET payload_json = json_set(payload_json, '$.nativeThreadRef.nativeId', 'fixture-cascade+')
         WHERE provider_thread_id = 'provider-ag';
         UPDATE orchestration_v2_projection_run_attempts
         SET payload_json = json_object('nativeThreadId', 'fixture-cascade+')
         WHERE attempt_id = 'attempt-ag';",
    ).unwrap();
    db.execute(
        "UPDATE orchestration_v2_projection_runs SET status = 'running', payload_json = ?1 WHERE run_id = 'run-ag'",
        [json!({"startedAt": started, "synthetic_body": "private fixture body"}).to_string()],
    ).unwrap();

    let conversations = fixture.path("home/conversations");
    fs::create_dir(&conversations).unwrap();
    rusqlite::Connection::open(conversations.join("fixture-cascade+.db")).unwrap()
        .execute_batch(include_str!("../../../tests/fixtures/compatibility/antigravity-acp-1.5.18/conversations/fixture-cascade+.db.sql"))
        .unwrap();
    let account = "home/transcript-account";
    let transcript = format!(
        "{account}/antigravity-acp/brain/fixture-cascade+/.system_generated/logs/transcript.jsonl"
    );
    fixture.write(&transcript, line(json!({
        "step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
        "created_at": ended, "model": "fixture-model", "input_tokens": 13, "cache_read_tokens": 3,
        "content": "private fixture body", "thinking": "private fixture body"
    })).as_bytes());
    let push = || {
        fixture
            .push_command(&url)
            .arg("--t3-db")
            .arg(&t3)
            .arg("--antigravity-conversations")
            .arg(&conversations)
            .args([
                "--t3-provider-instance",
                "local-ag-instance",
                "--antigravity-transcript-account",
            ])
            .arg(fixture.path(account))
            .output()
            .unwrap()
    };
    let state = || -> serde_json::Value {
        serde_json::from_slice(&fs::read(fixture.path("state/push.json")).unwrap()).unwrap()
    };
    let prefix = format!("{ANTIGRAVITY_TELEMETRY_DIR}/{ANTIGRAVITY_TELEMETRY_DB}");
    let path = fixture.copy_path(prefix);
    let read_row = |sql| -> serde_json::Value {
        let conn = rusqlite::Connection::open(&path).unwrap();
        let row: String = conn.query_row(sql, [], |row| row.get(0)).unwrap();
        assert!(!row.contains("private fixture body"));
        serde_json::from_str(&row).unwrap()
    };

    assert_ok(&push(), "initial Antigravity push");
    let watermark = state()["antigravity"]["watermark"].as_i64().unwrap();
    assert!(state()["antigravity"]["last_daily"].is_number());
    assert!(read_row("SELECT row FROM runs")["ended_at"].is_null());
    assert_eq!(read_row("SELECT row FROM steps")["prompt_size_tokens"], 16);
    let first_version = read_row("SELECT row FROM runs")["updated_at"].clone();

    db.execute(
        "UPDATE orchestration_v2_projection_runs SET status = 'completed', completed_at = ?1,
         payload_json = json_set(payload_json, '$.completedAt', ?1) WHERE run_id = 'run-ag'",
        [&ended],
    )
    .unwrap();
    db.execute(
        "UPDATE orchestration_v2_projection_run_attempts SET status = 'completed' WHERE attempt_id = 'attempt-ag'",
        [],
    ).unwrap();

    let backup = path.with_extension("saved");
    fs::rename(&path, &backup).unwrap();
    fs::create_dir(&path).unwrap();
    let refused = push();
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("antigravity-telemetry: 400"));
    assert_eq!(state()["antigravity"]["watermark"], watermark);
    fs::remove_dir(&path).unwrap();
    fs::rename(backup, &path).unwrap();

    assert_ok(&push(), "retry Antigravity push");
    assert!(state()["antigravity"]["watermark"].as_i64().unwrap() > watermark);
    let completed = read_row("SELECT row FROM runs");
    assert_eq!(completed["duration_ms"], 5_000);
    assert_ne!(completed["updated_at"], first_version);
    assert_eq!(completed["ended_at"], ended);
    assert_eq!(read_row("SELECT row FROM steps")["input_tokens"], 13);
}

#[cfg(feature = "asi-query")]
#[test]
fn push_carries_only_typed_card_text_in_facts_and_query_merges_hosts() {
    let mut fixture = Fixture::new();
    let token = pair_fixture(&fixture.dir());
    fixture.write("token", token.as_bytes());
    private(&fixture.path("token"));
    let url = fixture.start_receiver();
    let private = "UNRELATED-PRIVATE-PROMPT";
    let write_card = |home: &str, title: &str, stream: &str, now: &str| {
        let title = line(json!({"type":"custom-title", "sessionId":"lane", "customTitle":title}));
        let card = format!(
            "Stream: {stream}\nLane goal: Ship the query\nNumber: 1\nNow: {now}\nNext owner decision: none"
        );
        fixture.write(
            &format!("{home}/{LOG}"),
            (claude(private) + &title + &assistant(&card)).as_bytes(),
        );
    };
    write_card("home", "Remote Manager", "Remote", SECRET);
    write_card("viewer", "Local Manager", "Local", "review");
    fixture.write("viewer/proc/sys/kernel/hostname", b"desktop\n");

    let command = |home: &str, cache: &str| {
        let mut command = semon();
        command
            .env("HOME", fixture.path(home))
            .env("XDG_STATE_HOME", fixture.path(cache))
            .stdin(Stdio::null());
        command
    };
    let home_flags = |home: &str, cache: &str| {
        [
            ("--claude-home", format!("{home}/claude")),
            ("--codex-home", format!("{home}/codex")),
            ("--proc-root", format!("{home}/proc")),
            ("--cache", format!("{cache}/index.json")),
        ]
        .into_iter()
        .flat_map(|(flag, path)| [PathBuf::from(flag), fixture.path(&path)])
        .collect::<Vec<_>>()
    };
    for (home, cache) in [("home", "state"), ("viewer", "viewer/state")] {
        let output = command(home, cache)
            .args(["analytics", "materialize", "--all"])
            .args(home_flags(home, cache))
            .output()
            .unwrap();
        assert_ok(&output, "materialize cards");
    }

    assert_ok(&fixture.push(&url), "push without card opt-in");
    let facts: serde_json::Value = serde_json::from_slice(&fixture.copy("facts.json")).unwrap();
    assert!(facts.get("stream_cards").is_none());
    let output = fixture
        .push_command(&url)
        .arg("--stream-cards")
        .output()
        .unwrap();
    assert_ok(&output, "push with cards");
    let facts = String::from_utf8(fixture.copy("facts.json")).unwrap();
    assert!(!facts.contains(private));
    assert!(!facts.contains(SECRET));
    let facts: serde_json::Value = serde_json::from_str(&facts).unwrap();
    let remote = &facts["stream_cards"][0];
    assert_eq!(facts["stream_cards"].as_array().unwrap().len(), 1);
    let namespace = semon_sessions::read_analytics_namespace(&fixture.path("state"))
        .unwrap()
        .unwrap();
    assert_eq!(facts["analytics_namespace"], namespace);
    assert_eq!(
        *remote,
        json!({
            "session_uid": format!("{namespace}/claude/lane"),
            "title": "Remote Manager", "state": "ended",
            "last_message_at": 1790676001000_i64, "card_posted_at": 1790676001000_i64,
            "stream": "Remote", "lane_goal": "Ship the query", "number": "1",
            "now": "*".repeat(SECRET.len()), "next_owner_decision": "none"
        })
    );
    assert_eq!(fixture.copy(LOG), fixture.redacted(LOG));

    let query = || {
        let output = command("viewer", "viewer/state")
            .args(["query", "stream_cards", "--all", "--received-cards"])
            .arg(fixture.dir())
            .args(home_flags("viewer", "viewer/state"))
            .output()
            .unwrap();
        assert_ok(&output, "query merged cards");
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let merged = query();
    let cards = merged["cards"].as_array().unwrap();
    assert_eq!(cards.len(), 2);
    let local = cards.iter().find(|card| card["host"] == "desktop").unwrap();
    assert_eq!(local["stream"], "Local");
    let mut received = remote.clone();
    received["host"] = json!("laptop");
    assert!(cards.contains(&received));

    let file = fs::File::options()
        .write(true)
        .open(
            fixture
                .dir()
                .join("machines/machine-6754a9c1e83f27b4/facts.json"),
        )
        .unwrap();
    file.set_times(
        fs::FileTimes::new().set_modified(std::time::SystemTime::now() - Duration::from_secs(180)),
    )
    .unwrap();
    received["state"] = json!("offline");
    assert!(query()["cards"].as_array().unwrap().contains(&received));
}

#[test]
fn push_copies_a_home_into_semon_receive() {
    let mut fixture = Fixture::new();
    let dir = fixture.dir();

    let token = pair_fixture(&dir);
    fixture.write("token", token.as_bytes());
    private(&fixture.path("token"));

    let url = fixture.start_receiver();
    assert!(url.starts_with("http://127.0.0.1:"), "{url}");

    // One Claude session, with a secret in it, and one Codex run.
    let log = format!("home/{LOG}");
    fixture.write(
        &log,
        (claude(&format!("deploy with {SECRET} please")) + &assistant("deployed")).as_bytes(),
    );
    let rollout = format!("home/{ROLLOUT}");
    fixture.write(
        &rollout,
        [
            line(json!({"timestamp": "2026-09-29T10:00:00.000Z", "type": "session_meta",
                "payload": {"id": "cx", "cwd": "/work/app", "originator": "codex_exec", "thread_source": "user"}})),
            line(json!({"timestamp": "2026-09-29T10:00:01.000Z", "type": "response_item",
                "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Fix the lexer"}]}})),
            line(json!({"timestamp": "2026-09-29T10:00:02.000Z", "type": "response_item",
                "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Fixed"}]}})),
        ]
        .concat()
        .as_bytes(),
    );
    fixture.write("home/claude/settings.json", b"{\"NEVER\":\"SENT\"}");
    fixture.write("home/machine-id", b"11111111111111111111111111111111\n");

    let pushed = fixture.push(&url);
    assert_ok(&pushed, "the first push");
    assert_eq!(fixture.copy(LOG), fixture.redacted(LOG));
    assert!(!String::from_utf8_lossy(&fixture.copy(LOG)).contains(SECRET));
    assert_eq!(fixture.copy(ROLLOUT), fixture.redacted(ROLLOUT));
    assert!(fixture.copy(ROLLOUT).len() > 100);
    let machine = dir.join("machines/machine-6754a9c1e83f27b4");
    assert!(!machine.join("claude/settings.json").exists());
    let facts = semon_sessions::read_facts(&machine.join("facts.json")).unwrap();
    assert_eq!(facts.hostname, "laptop");
    assert_eq!(
        facts.host_id.as_deref(),
        Some("host-id:36e593bd7b71bfcd0d3796c23b8e5cf47b9366f55925f9ed2678324efdeda747")
    );
    assert!(facts.analytics_namespace.is_none());
    assert!(!fixture.path("state/analytics-namespace").exists());

    // The native Viewer tree names both pushed sessions and their machine.
    let tree = fixture.tree();
    assert_eq!(tree["schema_version"], 1);
    let roots = tree["roots"].as_array().unwrap();
    assert_eq!(roots.len(), 2);
    for session in ["lane", "cx"] {
        let found = roots.iter().find(|root| root["id"] == session).unwrap();
        assert_eq!(found["machine"], "laptop");
    }
    // The pushed facts still qualify an up machine independently of history.
    let options = semon_sessions::Options {
        cache: fixture.path("viewer/state/index.json"),
        claude_home: fixture.path("viewer/claude"),
        codex_home: fixture.path("viewer/codex"),
        copilot_home: fixture.path("viewer/copilot"),
        proc_root: fixture.path("home/proc"),
        all: true,
        ..Default::default()
    };
    let core = semon_sessions::ViewerCore::with_received(
        Vec::new(),
        semon_sessions::ReceivedMachines::new(&dir, &options),
    );
    let reply = core.respond("GET", "/api/viewer/home", "", None);
    assert_eq!(reply.status, 200);
    let overview: serde_json::Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(overview["machines"].as_array().unwrap().len(), 1);
    assert_eq!(overview["machines"][0]["label"], "laptop");
    assert_eq!(overview["machines"][0]["up"], true);
    core.close();

    // Paired push discovers new supported files on each pass.
    fixture.write(
        "home/claude/projects/-work-app/unapproved.jsonl",
        claude("future source").as_bytes(),
    );

    // Rewritten shorter: sent again whole, with replace.
    fixture.write(&log, claude("rewritten").as_bytes());
    let pushed = fixture.push(&url);
    assert_ok(&pushed, "the push after a rewrite");
    assert!(
        machine
            .join("claude/projects/-work-app/unapproved.jsonl")
            .exists()
    );
    assert!(
        stderr(&pushed).contains("1 sent again whole"),
        "{}",
        stderr(&pushed)
    );
    assert_eq!(fixture.copy(LOG), claude("rewritten").into_bytes());

    // The receiver loses its copy: the next append gets a 409 with length
    // 0, and the client sends the file again from the start.
    fs::remove_file(machine.join(LOG)).unwrap();
    fixture.append(&log, claude(&format!("more {SECRET}")).as_bytes());
    let pushed = fixture.push(&url);
    assert_ok(&pushed, "the push after the copy was lost");
    assert_eq!(fixture.copy(LOG), fixture.redacted(LOG));
    assert_eq!(
        fixture.copy(LOG).len(),
        fs::read(fixture.path(&log)).unwrap().len()
    );

    // Revoked while the receiver runs: the next push is refused.
    let registry = semon_push::enrollment::Registry::read_current(&dir).unwrap();
    semon_push::simple_pair::unpair(&dir, &registry.machines()[0].id, u64::MAX - 1).unwrap();
    fixture.append(&log, claude("after the revoke").as_bytes());
    let pushed = fixture.push(&url);
    assert!(!pushed.status.success());
    assert!(
        stderr(&pushed).contains("refused the token (401)"),
        "{}",
        stderr(&pushed)
    );
    assert_ne!(fixture.copy(LOG), fixture.redacted(LOG));
}

#[cfg(unix)]
#[test]
fn push_watch_ships_through_rebuilds_on_both_hosts_and_viewer_serves_history() {
    use std::time::Instant;

    fn wait_for(seconds: u64, description: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while !ready() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {description}"
            );
            thread::sleep(Duration::from_millis(40));
        }
    }

    fn refuse(cache: &Path) -> Vec<u8> {
        let path = cache.with_extension("sqlite3");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA journal_mode=DELETE; CREATE TABLE pre_rebuild(value TEXT); INSERT INTO pre_rebuild VALUES ('preserve'); PRAGMA user_version=49;").unwrap();
        drop(db);
        fs::read(path).unwrap()
    }

    fn hold_replay(cache: &Path, source: &Path) -> fs::File {
        let locks = cache.with_extension("source-locks");
        fs::create_dir_all(&locks).unwrap();
        let key = semon_push::wire::sha256_hex(source.to_str().unwrap().as_bytes());
        let lock = fs::File::create(locks.join(key)).unwrap();
        lock.lock().unwrap();
        lock
    }

    fn staged(cache: &Path) -> bool {
        fs::read_dir(cache.parent().unwrap()).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".index-rebuild-")
        })
    }

    const MACHINE: &str = "machine-6754a9c1e83f27b4";
    let mut fixture = Fixture::new();
    let token = pair_fixture(&fixture.dir());
    fixture.write("token", token.as_bytes());
    private(&fixture.path("token"));
    let log = format!("home/{LOG}");
    let initial = claude("retained at startup");
    fixture.write(&log, initial.as_bytes());
    let receiver = fixture.dir();
    let raw = semon_push::receiver::Receiver::new(&receiver).unwrap();
    let seeded = raw.append(
        MACHINE,
        &semon_push::wire::Append {
            relocation: None,
            generation: Some("a".repeat(32)),
            root: "claude".into(),
            path: LOG.strip_prefix("claude/").unwrap().into(),
            redactor_version: semon_push::redact::VERSION,
            offset: 0,
            head_sha256: semon_push::wire::head_sha256(initial.as_bytes()),
            bytes: semon_push::wire::base64_encode(initial.as_bytes()),
            replace: false,
        },
    );
    assert_eq!(seeded.status, 200, "{seeded:?}");
    drop(raw);

    let received_cache = fixture.path(&format!(
        "receiver-state/semon/analytics-store/received-indexes/{MACHINE}/sessions-index.json"
    ));
    let origin_cache = fixture.path("state/index.json");
    let received_before = refuse(&received_cache);
    let origin_before = refuse(&origin_cache);
    let received_lock = hold_replay(
        &received_cache,
        &receiver.join("machines").join(MACHINE).join(LOG),
    );
    let origin_lock = hold_replay(&origin_cache, &fixture.path(&log));
    let (read_token, _) =
        semon_push::read_token::create(&receiver, semon_push::simple_pair::now().unwrap()).unwrap();
    let headers = format!("Authorization: Bearer {}\r\n", read_token.expose());
    let route = format!("/api/sessions?machine={MACHINE}&sid=lane");

    let url = fixture.start_receiver();
    wait_for(60, "receiver replay to take its snapshot", || {
        let _ = http(&url, &route, &headers, None);
        staged(&received_cache)
    });
    let progress = http(&url, &route, &headers, None);
    assert!(progress.starts_with("HTTP/1.1 503"), "{progress}");
    assert!(
        progress.contains("Rebuilding history (0 of 1 sources)"),
        "{progress}"
    );
    let old_copy = fixture.copy(LOG);
    fixture.append(
        &log,
        claude("queued during the receiver rebuild").as_bytes(),
    );
    let started = Instant::now();
    let mut child = fixture
        .push_command(&url)
        .arg("--watch")
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let watch_stderr = child.stderr.take().unwrap();
    let _watch = Ended(Some(child));
    let (lines, messages) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(watch_stderr).lines() {
            let Ok(line) = line else { break };
            eprintln!("[push] {line}");
            let _ = lines.send(line);
        }
    });
    const REBUILD_REASON: &str = "receiver is rebuilding history";
    wait_for(15, "the watcher to report a refused append", || {
        messages
            .try_iter()
            .any(|line| line.contains(REBUILD_REASON))
    });
    let state: serde_json::Value =
        serde_json::from_slice(&fs::read(fixture.path("state/push.json")).unwrap()).unwrap();
    assert!(
        state["files"][LOG].is_null(),
        "the refused append has no ACK"
    );
    assert_eq!(fixture.copy(LOG), old_copy);

    let push_headers = format!("Authorization: Bearer {token}\r\n");
    let pending = fixture.redacted(LOG);
    let replace = semon_push::wire::Append {
        relocation: None,
        generation: Some("b".repeat(32)),
        root: "claude".into(),
        path: LOG.strip_prefix("claude/").unwrap().into(),
        redactor_version: semon_push::redact::VERSION,
        offset: 0,
        head_sha256: semon_push::wire::head_sha256(&pending),
        bytes: semon_push::wire::base64_encode(&pending),
        replace: true,
    };
    let facts = semon_sessions::Facts::default();
    let telemetry = semon_push::wire::T3TelemetryPush {
        version: semon_push::wire::T3_TELEMETRY_VERSION,
        observed_at_ms: 1,
        snapshot: Default::default(),
    };
    for (route, payload) in [
        ("/v1/push/append", serde_json::to_string(&replace).unwrap()),
        ("/v1/push/facts", serde_json::to_string(&facts).unwrap()),
        (
            "/v1/push/t3-telemetry",
            serde_json::to_string(&telemetry).unwrap(),
        ),
        (
            "/v1/push/magpie-cache-receipts",
            r#"{"version":1,"pairs":{"session":["response"]}}"#.to_owned(),
        ),
    ] {
        let reply = http(&url, route, &push_headers, Some(&payload));
        let (head, body) = reply.split_once("\r\n\r\n").unwrap();
        assert!(
            head.starts_with("HTTP/1.1 503 Service Unavailable"),
            "{reply}"
        );
        assert!(head.contains("\r\nRetry-After: 60"), "{reply}");
        let refusal: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(refusal["code"], "receiver_rebuilding");
        assert!(refusal["error"].is_string());
    }
    wait_for(
        20,
        "the receiver to accept a heartbeat during replay",
        || {
            serde_json::from_slice::<serde_json::Value>(&fixture.copy("status.json"))
                .is_ok_and(|status| status["observation"]["phase"] == "waiting_to_retry")
        },
    );
    assert_eq!(
        semon_sessions::analytics_index_path(&received_cache),
        received_cache.with_extension("sqlite3")
    );
    assert_eq!(fixture.copy(LOG), old_copy, "no append after the snapshot");
    drop(received_lock);

    wait_for(60, "receiver Index publication", || {
        semon_sessions::analytics_index_path(&received_cache)
            != received_cache.with_extension("sqlite3")
    });
    wait_for(90, "the same watcher to resend after the pause", || {
        fixture.copy(LOG) == fixture.redacted(LOG)
    });
    assert!(started.elapsed() >= Duration::from_secs(60));
    assert!(
        !messages
            .try_iter()
            .any(|line| line.contains(REBUILD_REASON))
    );

    wait_for(60, "origin replay to take its snapshot", || {
        staged(&origin_cache)
    });
    fixture.append(&log, claude("shipped during the origin rebuild").as_bytes());
    wait_for(15, "shipping while origin replay is blocked", || {
        fixture.copy(LOG) == fixture.redacted(LOG)
    });
    assert_eq!(
        semon_sessions::analytics_index_path(&origin_cache),
        origin_cache.with_extension("sqlite3")
    );
    drop(origin_lock);
    wait_for(60, "origin Index publication", || {
        semon_sessions::analytics_index_path(&origin_cache)
            != origin_cache.with_extension("sqlite3")
    });
    assert_eq!(fixture.copy(LOG), fixture.redacted(LOG));
    assert_eq!(
        fs::read(origin_cache.with_extension("sqlite3")).unwrap(),
        origin_before
    );
    assert_eq!(
        fs::read(received_cache.with_extension("sqlite3")).unwrap(),
        received_before
    );
    wait_for(60, "receiver Viewer to serve the recovered session", || {
        let reply = http(&url, &route, &headers, None);
        if !reply.starts_with("HTTP/1.1 200") {
            return false;
        }
        let (_, body) = reply.split_once("\r\n\r\n").unwrap();
        let catalog: serde_json::Value = serde_json::from_str(body).unwrap();
        catalog["items"]
            .as_array()
            .is_some_and(|items| items.len() == 1)
    });
}

#[cfg(unix)]
#[test]
fn push_watch_stops_on_ctrl_c_and_holds_its_state_alone_until_then() {
    push_watch_stops_on("INT", 2);
}

#[cfg(unix)]
#[test]
fn push_watch_stops_on_sigterm_and_holds_its_state_alone_until_then() {
    push_watch_stops_on("TERM", 15);
}

// Ended if the test fails before the watch does.
#[cfg(unix)]
struct Ended(Option<Child>);

#[cfg(unix)]
impl Drop for Ended {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// `semon push --watch` ends on SIG`name` (Ctrl-C, or a service manager's
/// stop) through its stop, not by the signal's default action alone: it
/// says so, then ends by that signal as it always did. While it runs, a
/// second push with its state fails at once; after, the state lock is
/// free.
#[cfg(unix)]
fn push_watch_stops_on(name: &str, number: i32) {
    use std::os::unix::process::ExitStatusExt;

    let mut fixture = Fixture::new();
    let dir = fixture.dir();
    let token = pair_fixture(&dir);
    fixture.write("token", token.as_bytes());
    private(&fixture.path("token"));
    let url = fixture.start_receiver();
    let log = format!("home/{LOG}");
    fixture.write(&log, claude("watched").as_bytes());

    let mut watch = fixture
        .push_command(&url)
        .arg("--watch")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let said_on = watch.stderr.take().unwrap();
    let mut watch = Ended(Some(watch));
    let watch = watch.0.as_mut().unwrap();
    let (lines, said) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(said_on).lines() {
            let Ok(line) = line else { break };
            eprintln!("[push --watch] {line}");
            let _ = lines.send(line);
        }
    });

    // Synchronize with the completed initial pass through its progress event.
    loop {
        let line = said
            .recv_timeout(Duration::from_secs(60))
            .expect("watch initial pass");
        if line.starts_with("semon push: ") && line.contains(" files, ") {
            break;
        }
    }
    assert_eq!(fixture.copy(LOG), fixture.redacted(LOG));

    let second = fixture.push(&url);
    assert!(!second.status.success());
    assert!(
        stderr(&second).contains("already running"),
        "{}",
        stderr(&second)
    );

    let interrupted = Command::new("kill")
        .args([format!("-{name}"), watch.id().to_string()])
        .status()
        .unwrap();
    assert!(interrupted.success());
    // The stop message is the handoff point, even before reaping the process.
    loop {
        let line = said
            .recv_timeout(Duration::from_secs(60))
            .expect("the watch didn't stop through its stop");
        if line == "semon push: stopped" {
            break;
        }
    }
    fixture.append(&log, claude("after the stop").as_bytes());
    let pushed = fixture.push(&url);
    assert_ok(&pushed, "a push after the watch stopped");
    assert_eq!(fixture.copy(LOG), fixture.redacted(LOG));

    let status = watch.wait().unwrap();
    assert_eq!(status.signal(), Some(number), "{status:?}");
}

#[test]
fn pair_and_unpair_commands_store_replace_and_revoke_configuration() {
    use std::os::unix::fs::PermissionsExt;
    let mut f = Fixture::new();
    let url = f.start_receiver();
    let config = f.path("config");
    let pair_path = config.join("semon/pair.json");
    // Pair/unpair must never contact the host's service manager, including in CI.
    let fake_bin = f.path("fake-service-bin");
    fs::create_dir_all(&fake_bin).unwrap();
    for program in ["systemctl", "loginctl", "launchctl"] {
        let path = fake_bin.join(program);
        fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let issue = || {
        let output = semon()
            .args(["pair", "--dir"])
            .arg(f.dir())
            .output()
            .unwrap();
        assert_ok(&output, "receiver pair");
        String::from_utf8(output.stdout)
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .to_owned()
    };
    let run_pair = |code: &str| {
        semon()
            .args(["pair", &url, code])
            .env("PATH", &fake_bin)
            .env("XDG_CONFIG_HOME", &config)
            .env("HOME", f.path("home"))
            .output()
            .unwrap()
    };
    let first = run_pair(&issue());
    assert_ok(&first, "machine pair");
    assert!(
        String::from_utf8(first.stdout)
            .unwrap()
            .contains("Background sync started; logs:")
    );
    let first: serde_json::Value = serde_json::from_slice(&fs::read(&pair_path).unwrap()).unwrap();
    assert_eq!(
        fs::metadata(&pair_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_ok(&run_pair(&issue()), "re-pair");
    let second: serde_json::Value = serde_json::from_slice(&fs::read(&pair_path).unwrap()).unwrap();
    assert_eq!(first["machine_id"], second["machine_id"]);
    assert_ne!(first["token"], second["token"]);
    let home = f.path("home");
    let pushed = semon()
        .arg("push")
        .arg("--state")
        .arg(f.path("paired-state.json"))
        .arg("--claude-home")
        .arg(home.join("claude"))
        .arg("--codex-home")
        .arg(home.join("codex"))
        .arg("--copilot-home")
        .arg(home.join("copilot"))
        .arg("--proc-root")
        .arg(home.join("proc"))
        .arg("--cache")
        .arg(f.path("paired-cache"))
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config)
        .output()
        .unwrap();
    assert_ok(&pushed, "push with pair.json defaults");
    assert!(
        f.dir()
            .join(format!(
                "machines/{}/facts.json",
                second["machine_id"].as_str().unwrap()
            ))
            .is_file()
    );
    let output = semon()
        .arg("unpair")
        .env("PATH", &fake_bin)
        .env("HOME", f.path("home"))
        .env("XDG_CONFIG_HOME", &config)
        .output()
        .unwrap();
    assert_ok(&output, "machine unpair");
    assert!(!pair_path.exists());
    // A container without a user bus/logind still pairs and can be unpaired.
    for program in ["systemctl", "loginctl", "launchctl"] {
        fs::write(fake_bin.join(program), "#!/bin/sh\nexit 1\n").unwrap();
    }
    let without_init = run_pair(&issue());
    assert_ok(&without_init, "pair without user service manager");
    let message = String::from_utf8(without_init.stdout).unwrap();
    assert!(message.contains("Background sync is not running"));
    assert!(message.contains("push --watch"));
    assert!(pair_path.exists());
    let output = semon()
        .args(["unpair", second["machine_id"].as_str().unwrap(), "--dir"])
        .arg(f.dir())
        .output()
        .unwrap();
    assert_ok(&output, "receiver unpair");
    // Losing reachability still removes the local configuration with a warning.
    let mut child = f.receiver.take().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    let output = semon()
        .arg("unpair")
        .env("PATH", &fake_bin)
        .env("HOME", f.path("home"))
        .env("XDG_CONFIG_HOME", &config)
        .output()
        .unwrap();
    assert_ok(&output, "offline unpair");
    assert!(stderr(&output).contains("warning: receiver unreachable"));
    assert!(!pair_path.exists());
}

fn http(url: &str, path: &str, headers: &str, body: Option<&str>) -> String {
    let method = if body.is_some() { "POST" } else { "GET" };
    http_method(url, method, path, headers, body.unwrap_or(""))
}

fn http_method(url: &str, method: &str, path: &str, headers: &str, body: &str) -> String {
    use std::io::{Read, Write};
    let address = url.strip_prefix("http://").unwrap();
    let mut socket = std::net::TcpStream::connect(address).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    write!(socket, "{method} {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}", body.len()).unwrap();
    let mut reply = String::new();
    socket.read_to_string(&mut reply).unwrap();
    reply
}

#[cfg(feature = "asi-query")]
#[test]
fn receiver_codex_quota_serves_only_the_selected_enrolled_source() {
    use semon_asi::{Clock, SystemClock, antigravity_telemetry::Timestamp};
    use semon_push::{receiver::Receiver, wire};
    use semon_sessions::{Options, ReceivedMachines};

    const MACHINE: &str = "machine-6754a9c1e83f27b4";
    const UNENROLLED: &str = "machine-aaaaaaaaaaaaaaaa";
    const QUOTA: &str = "/api/analytics/codex-quota";

    let mut fixture = Fixture::new();
    let receiver_dir = fixture.dir();
    pair_fixture(&receiver_dir);
    fs::create_dir_all(receiver_dir.join("machines").join(UNENROLLED)).unwrap();
    let observed = SystemClock.now_ms();
    let timestamp = String::from(Timestamp::from_ms(observed));
    let rollout = [
        line(json!({"timestamp":timestamp,"type":"session_meta",
            "payload":{"id":"cx","cwd":"/work/app","originator":"codex_exec","thread_source":"user"}})),
        line(json!({"timestamp":timestamp,"type":"event_msg","payload":{
            "type":"token_count","rate_limits":{
                "primary":{"window_minutes":300,"resets_in_seconds":1800},
                "secondary":{"window_minutes":10080,"used_percent":27.5,"resets_in_seconds":3600}
            }
        }})),
    ].concat();
    let seeded = Receiver::new(&receiver_dir).unwrap().append(
        MACHINE,
        &wire::Append {
            relocation: None,
            generation: Some("a".repeat(32)),
            root: "codex".into(),
            path: ROLLOUT.strip_prefix("codex/").unwrap().into(),
            redactor_version: semon_push::redact::VERSION,
            offset: 0,
            head_sha256: wire::head_sha256(rollout.as_bytes()),
            bytes: wire::base64_encode(rollout.as_bytes()),
            replace: false,
        },
    );
    assert_eq!(seeded.status, 200, "{seeded:?}");

    let options = Options {
        cache: fixture.path("receiver-state/index.json"),
        all: true,
        ..Options::default()
    };
    let sources = ReceivedMachines::new(&receiver_dir, &options)
        .analytics_sources()
        .unwrap();
    let [source] = sources.as_slice() else {
        panic!("expected one enrolled source");
    };
    assert_eq!(source.id, MACHINE);
    semon_sessions::collect(&source.options, &source.id).unwrap();

    let (read_token, _) =
        semon_push::read_token::create(&receiver_dir, semon_push::simple_pair::now().unwrap())
            .unwrap();
    let bearer = format!("Authorization: Bearer {}\r\n", read_token.expose());
    let url = fixture.start_receiver_with(&["--cache", options.cache.to_str().unwrap()]);
    let route = format!("{QUOTA}?source_key={MACHINE}");
    for headers in ["", "Authorization: Bearer invalid\r\n"] {
        let response = http(&url, &route, headers, None);
        assert!(response.starts_with("HTTP/1.1 403"), "{response}");
    }
    let response = http(&url, &route, &bearer, None);
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(
        headers
            .lines()
            .any(|line| line.eq_ignore_ascii_case("Cache-Control: no-store"))
    );
    let body: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(
        body,
        json!({
            "schema":"semon.codex_quota/v1",
            "provider":"codex",
            "source_key":MACHINE,
            "account":"unknown",
            "observed_at_ms":observed,
            "primary":{"state":"unknown","reason":"malformed"},
            "secondary":{"state":"available","window_minutes":10080,"used_percent":27.5,
                "resets_at":observed + 3_600_000}
        })
    );

    for (query, status) in [
        (format!("source_key={UNENROLLED}"), "404"),
        (format!("source_key=..%2F{MACHINE}"), "404"),
        (format!("source_key={MACHINE}&source_key={MACHINE}"), "400"),
    ] {
        let response = http(&url, &format!("{QUOTA}?{query}"), &bearer, None);
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status}")),
            "{response}"
        );
    }
}

#[test]
fn private_owner_log_push_api_and_privacy() {
    use std::collections::BTreeSet;

    use semon_push::{receiver::T3_TELEMETRY_FILE, wire::sha256_hex};
    use semon_sessions::owner_log::{Kind, entry_id};
    use serde_json::Value;

    const LIST: &str = "/api/owner-log/entries";
    const PUSH: &str = "/v1/push/owner-log";
    const READ: &str = "fixture-owner-reader";
    const PRIVATE_READ: &str = "fixture-owner-private-reader";
    const MARK: &str = "fixture-owner-marker";
    const BODY: &str = "  审阅 needle: \"asterisk*\"\n\n  exactly as typed  ";

    fn bearer(secret: &str) -> String {
        format!("Authorization: Bearer {secret}\r\n")
    }

    fn check(reply: &str, status: u16) -> Value {
        assert!(reply.starts_with(&format!("HTTP/1.1 {status} ")), "{reply}");
        assert!(reply.contains("\r\nCache-Control: no-store\r\n"));
        serde_json::from_str(reply.split_once("\r\n\r\n").unwrap().1).unwrap()
    }

    fn stop_receiver(fixture: &mut Fixture) {
        let mut receiver = fixture.receiver.take().unwrap();
        receiver.kill().unwrap();
        receiver.wait().unwrap();
    }

    let mut fixture = Fixture::new();
    let token = pair_fixture(&fixture.dir());
    fixture.write("token", token.as_bytes());
    private(&fixture.path("token"));
    let (viewer, _) =
        semon_push::read_token::create(&fixture.dir(), semon_push::simple_pair::now().unwrap())
            .unwrap();

    let empty = json!({"version":1,"entries":[],"gaps":[]}).to_string();
    let url = fixture.start_receiver();
    check(&http(&url, LIST, &bearer(viewer.expose()), None), 404);
    check(&http(&url, PUSH, &bearer(&token), Some(&empty)), 404);
    stop_receiver(&mut fixture);

    let db_path = fixture.path("t3.sqlite3");
    let db = rusqlite::Connection::open(&db_path).unwrap();
    db.execute_batch(include_str!(
        "../../../tests/fixtures/compatibility/t3-telemetry.sql"
    ))
    .unwrap();
    db.execute_batch(
        r#"ALTER TABLE orchestration_v2_projection_messages ADD COLUMN streaming INTEGER NOT NULL DEFAULT 0;
           ALTER TABLE orchestration_v2_projection_turn_items ADD COLUMN thread_id TEXT;
           INSERT INTO orchestration_v2_projection_threads VALUES
               ('thread-1', 'project-fixture', 'Fixture thread', '2000-01-01T00:00:00Z',
                strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), '{}');
           WITH RECURSIVE counts(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM counts WHERE n < 200)
           INSERT INTO orchestration_v2_projection_messages
           SELECT 'batch-' || n, 'thread-1', 'user', '2026-01-01T00:00:00Z',
                  '{"createdBy":"user","creationSource":"mobile","text":"searchable batch fixture"}',
                  NULL, 0 FROM counts;
           INSERT INTO orchestration_v2_projection_messages VALUES
               ('msg-2', 'thread-1', 'user', '2026-01-01T00:00:00Z',
                '{"createdBy":"user","creationSource":"desktop","text":"searchable public needle"}', NULL, 0),
               ('msg-3', 'thread-1', 'user', '2026-01-01T00:00:00Z',
                '{"createdBy":"user","creationSource":"desktop","text":"","context":{"records":[
                    {"kind":"preview-annotation","annotationId":"ann-1","comment":"preview fixture",
                     "pageUrl":"https://example.test/","targetSummary":"main"}]}}', NULL, 0);
           INSERT INTO orchestration_v2_projection_runtime_requests VALUES
               ('req-1', 'thread-1', 'node-1', NULL, 'user_input', 'resolved',
                '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', '{"answers":{"q":"card fixture"}}');"#,
    ).unwrap();
    db.execute(
        "INSERT INTO orchestration_v2_projection_messages VALUES
            ('msg-1', 'thread-1', 'user', '2026-01-01T00:00:00Z', ?1, NULL, 0)",
        [json!({"createdBy":"user","creationSource":"web","text":BODY}).to_string()],
    )
    .unwrap();
    db.execute_batch(
        "UPDATE orchestration_v2_projection_messages
            SET created_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE thread_id = 'thread-1';
         UPDATE orchestration_v2_projection_runtime_requests
            SET resolved_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE thread_id = 'thread-1';",
    )
    .unwrap();
    drop(db);

    let targets = fixture.path("targets.json");
    semon_push::write_private(
        &targets,
        br#"{"threads":["thread-1"],"source_host":"host-a","source_env_id":"env-1"}"#,
    )
    .unwrap();
    let config_path = fixture.path("owner-log.json");
    let store_path = fixture.path("owner-log.sqlite3");
    let mut config = json!({
        "store_path":store_path,
        "allowed_machines":["machine-aaaaaaaaaaaaaaaa"],
        "tokens":[
            {"id":"reader-1","sha256":sha256_hex(READ.as_bytes()),"scopes":["owner-log:read"]},
            {"id":"reader-2","sha256":sha256_hex(PRIVATE_READ.as_bytes()),"scopes":["owner-log:read-private"]},
            {"id":"mark-1","sha256":sha256_hex(MARK.as_bytes()),"scopes":["owner-log:mark-private"]}
        ]
    });
    semon_push::write_private(&config_path, config.to_string().as_bytes()).unwrap();
    let extra = ["--owner-log-config", config_path.to_str().unwrap()];
    let push = |fixture: &Fixture, url: &str| {
        fixture
            .push_command(url)
            .arg("--t3-db")
            .arg(&db_path)
            .arg("--owner-log-targets")
            .arg(&targets)
            .output()
            .unwrap()
    };
    let url = fixture.start_receiver_with(&extra);
    check(&http(&url, PUSH, &bearer(&token), Some(&empty)), 403);
    let refused = push(&fixture, &url);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("owner-log push refused (403)"));
    let state_path = fixture.path("state/push.json");
    let state: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    assert!(state.get("owner_log_cursors").is_none());
    stop_receiver(&mut fixture);

    config["allowed_machines"] = json!(["machine-6754a9c1e83f27b4"]);
    semon_push::write_private(&config_path, config.to_string().as_bytes()).unwrap();
    let url = fixture.start_receiver_with(&extra);
    assert_ok(
        &push(&fixture, &url),
        "owner log spanning two batch requests",
    );
    assert_ok(&push(&fixture, &url), "unchanged owner log");
    let state_raw = fs::read_to_string(&state_path).unwrap();
    let state: Value = serde_json::from_str(&state_raw).unwrap();
    assert!(state["owner_log_cursors"]["env-1"]["thread-1"]["backfill_completed_at"].is_string());
    assert!(!state_raw.contains("exactly as typed"));
    let telemetry = String::from_utf8(fixture.copy(T3_TELEMETRY_FILE)).unwrap();
    assert!(!telemetry.is_empty());
    for sentinel in [
        "exactly as typed",
        "searchable batch fixture",
        "preview fixture",
        "card fixture",
    ] {
        assert!(!telemetry.contains(sentinel), "{sentinel}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [
            &state_path,
            &store_path,
            &fixture.path("owner-log.sqlite3-wal"),
            &fixture.path("owner-log.sqlite3-shm"),
        ] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    let read = bearer(READ);
    let read_private = bearer(PRIVATE_READ);
    let mark = bearer(MARK);
    check(&http(&url, LIST, "", None), 401);
    check(&http(&url, LIST, &bearer(viewer.expose()), None), 401);
    check(&http(&url, LIST, &bearer(&token), None), 401);
    check(&http(&url, LIST, &mark, None), 403);
    let login = http(&url, &format!("/?t={}", viewer.expose()), "", None);
    let cookie = login
        .lines()
        .find_map(|line| line.strip_prefix("Set-Cookie: "))
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    check(
        &http(&url, LIST, &format!("Cookie: {cookie}\r\n"), None),
        401,
    );
    check(
        &http(&url, &format!("{LIST}?includePrivate=true"), &read, None),
        403,
    );
    for query in [
        "since=bad",
        "until=bad",
        "kind=other",
        "limit=0",
        "limit=201",
        "limit=bad",
        "cursor=broken",
        "includePrivate=1",
    ] {
        check(&http(&url, &format!("{LIST}?{query}"), &read, None), 400);
    }
    let too_many = ["missing"; 201].join(",");
    check(
        &http(&url, &format!("{LIST}?ids={too_many}"), &read, None),
        400,
    );

    let id = entry_id("env-1", "thread-1", Kind::Message, "msg-1");
    let other = entry_id("env-1", "thread-1", Kind::Message, "msg-2");
    let missing = entry_id("env-1", "thread-1", Kind::Message, "missing");
    let show = format!("{LIST}/{id}");
    let privacy = format!("{show}/privacy");
    let read_path = |path: &str, credential: &str| check(&http(&url, path, credential, None), 200);
    let original = read_path(&show, &read)["entry"].clone();
    assert_eq!(original["text"], BODY);
    assert_eq!(original["sha256"], sha256_hex(BODY.as_bytes()));
    assert_eq!(original["private"], false);
    assert!(original.get("cardAnswer").is_none());
    assert!(original.get("previewAnnotation").is_none());
    check(
        &http_method(&url, "PUT", &privacy, &read, r#"{"private":true}"#),
        403,
    );
    check(
        &http_method(
            &url,
            "PUT",
            &privacy,
            &mark,
            r#"{"private":true,"extra":false}"#,
        ),
        400,
    );
    check(
        &http_method(&url, "PUT", &privacy, &mark, &" ".repeat(4097)),
        413,
    );
    check(
        &http_method(
            &url,
            "PUT",
            &format!("{LIST}/{missing}/privacy"),
            &mark,
            r#"{"private":true}"#,
        ),
        404,
    );
    let marked = check(
        &http_method(&url, "PUT", &privacy, &mark, r#"{"private":true}"#),
        200,
    );
    assert_eq!(marked["private"], true);
    assert!(marked["updatedAt"].is_string());
    let hidden = check(&http(&url, &show, &read, None), 404);
    assert_eq!(
        hidden,
        check(&http(&url, &format!("{LIST}/{missing}"), &read, None), 404)
    );
    assert_eq!(read_path(&show, &read_private)["entry"]["private"], true);
    let ids = format!("{LIST}?ids={id},{other},{missing}");
    let batch = read_path(&ids, &read);
    assert_eq!(batch["entries"].as_array().unwrap().len(), 1);
    assert_eq!(batch["entries"][0]["entryId"], other);
    assert_eq!(
        read_path(&ids, &read_private)["entries"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let ids_without_private = format!("{ids}&includePrivate=false");
    assert_eq!(
        read_path(&ids_without_private, &read_private)["entries"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let needle = format!("{LIST}?q=%22needle%22");
    assert_eq!(
        read_path(&needle, &read)["entries"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        read_path(&needle, &read_private)["entries"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let unicode = format!("{LIST}?q=%E5%AE%A1%E9%98%85");
    assert!(
        read_path(&unicode, &read)["entries"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        read_path(&unicode, &read_private)["entries"][0]["entryId"],
        id
    );
    for q in ["%22", "AND+OR", "x%3Ay", "x-y", "%2A", "+%20+"] {
        read_path(&format!("{LIST}?q={q}"), &read);
    }
    let cards = read_path(&format!("{LIST}?kind=card_answer&q=card"), &read);
    assert_eq!(
        cards["entries"][0]["cardAnswer"]["freeText"],
        "card fixture"
    );
    let previews = read_path(&format!("{LIST}?kind=preview_annotation&q=preview"), &read);
    assert_eq!(
        previews["entries"][0]["previewAnnotation"]["selector"],
        "main"
    );

    let mut after = String::new();
    let mut seen = BTreeSet::new();
    for _ in 0..6 {
        let page = read_path(&format!("{LIST}?limit=50{after}"), &read);
        assert_eq!(page["schema"], "semon-owner-log/v1");
        assert_eq!(page["gapCount"], 1);
        assert!(page["latestCapturedAt"].is_string());
        for entry in page["entries"].as_array().unwrap() {
            let entry = entry["entryId"].as_str().unwrap();
            assert_ne!(entry, id);
            assert!(seen.insert(entry.to_owned()));
        }
        let Some(cursor) = page["nextCursor"].as_str() else {
            break;
        };
        after = format!("&cursor={cursor}");
    }
    assert_eq!(seen.len(), 203);
    let gaps = read_path("/api/owner-log/gaps?limit=1", &read);
    let gap = &gaps["gaps"][0];
    assert_eq!(gap["reason"], "history_unavailable_or_compacted");
    assert!(gap["recordedAt"].is_string());
    let after_gap = read_path("/api/owner-log/gaps?since=9999-01-01T00%3A00%3A00Z", &read);
    assert!(after_gap["gaps"].as_array().unwrap().is_empty());

    let mut replay = original.clone();
    let object = replay.as_object_mut().unwrap();
    object.remove("private");
    object.remove("capturedAt");
    object.insert("text".into(), json!("replacement fixture"));
    object.insert("sha256".into(), json!(sha256_hex(b"replacement fixture")));
    let mut gap_replay = gap.clone();
    gap_replay.as_object_mut().unwrap().remove("recordedAt");
    let from = gap["fromAt"].as_str().unwrap().strip_suffix('Z').unwrap();
    gap_replay["fromAt"] = json!(format!("{from}+00:00"));
    let replay = json!({"version":1,"entries":[replay],"gaps":[gap_replay]}).to_string();
    let ack = check(&http(&url, PUSH, &bearer(&token), Some(&replay)), 200);
    assert_eq!(ack["accepted_entries"], 0);
    assert_eq!(ack["duplicate_entries"], 1);
    assert_eq!(ack["duplicate_gaps"], 1);
    let unchanged = read_path(&show, &read_private);
    assert_eq!(unchanged["entry"]["text"], original["text"]);
    assert_eq!(unchanged["entry"]["sha256"], original["sha256"]);
    assert_eq!(unchanged["entry"]["capturedAt"], original["capturedAt"]);
    assert_eq!(unchanged["entry"]["private"], true);
    check(
        &http_method(&url, "PUT", &privacy, &mark, r#"{"private":false}"#),
        200,
    );
    assert_eq!(read_path(&show, &read)["entry"], original);
}

#[test]
fn receiver_viewer_read_tokens_login_revocation_and_route_separation() {
    use std::io::{Read, Write};
    fn header<'a>(response: &'a str, name: &str) -> &'a str {
        response
            .lines()
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.eq_ignore_ascii_case(name).then_some(value.trim())
            })
            .unwrap()
    }
    let mut f = Fixture::new();
    let mut url = f.start_receiver();
    let token_command = |arguments: &[&str]| {
        semon()
            .arg("token")
            .args(arguments)
            .arg("--dir")
            .arg(f.dir())
            .output()
            .unwrap()
    };
    let created = token_command(&[]);
    assert_ok(&created, "create read token");
    let secret = String::from_utf8(created.stdout).unwrap().trim().to_owned();
    let listing = token_command(&["--list"]);
    assert_ok(&listing, "list read tokens");
    let listing = String::from_utf8(listing.stdout).unwrap();
    assert!(!listing.contains(&secret));
    let id = listing
        .lines()
        .nth(1)
        .unwrap()
        .split('\t')
        .next()
        .unwrap()
        .to_owned();
    let stored = fs::read_to_string(f.dir().join("enrollment/registry.json")).unwrap();
    assert!(!stored.contains(&secret));
    assert!(stored.contains("created"));
    assert!(http(&url, "/", "", None).starts_with("HTTP/1.1 403"));
    let landing = http(&url, &format!("/?t={secret}&keep=1"), "", None);
    assert!(landing.starts_with("HTTP/1.1 303"), "{landing}");
    assert_eq!(header(&landing, "Location"), "/?keep=1");
    let set_cookie = header(&landing, "Set-Cookie");
    assert!(set_cookie.contains("HttpOnly; SameSite=Lax; Path=/"));
    assert!(!set_cookie.contains("Secure"));
    let cookie = set_cookie.split(';').next().unwrap().to_owned();
    // An empty receiver still serves the Viewer shell, which invites pairing.
    let empty_page = http(&url, "/", &format!("Cookie: {cookie}\r\n"), None);
    assert!(empty_page.starts_with("HTTP/1.1 200"), "{empty_page}");
    let inventory = http(
        &url,
        "/api/session-sources",
        &format!("Cookie: {cookie}\r\n"),
        None,
    );
    assert!(inventory.starts_with("HTTP/1.1 200"), "{inventory}");
    assert!(
        http(
            &url,
            "/api/session-sources",
            &format!("Authorization: Bearer {secret}\r\n"),
            None
        )
        .starts_with("HTTP/1.1 200")
    );
    // Neither a malformed duplicate login nor a network-path redirect is admitted.
    assert!(http(&url, &format!("/?t={secret}&t={secret}"), "", None).starts_with("HTTP/1.1 403"));
    assert!(
        http(&url, &format!("//other.example/?t={secret}"), "", None).starts_with("HTTP/1.1 403")
    );
    // Pairing and push credentials cannot authorize read routes, or each other's routes.
    let (code, _) =
        semon_push::simple_pair::issue(&f.dir(), semon_push::simple_pair::now().unwrap()).unwrap();
    let pair_body = serde_json::json!({"version":1,"code":code.expose(),"machine_id":"machine-6754a9c1e83f27b4","hostname":"laptop"}).to_string();
    assert!(
        http(
            &url,
            "/v1/pair",
            &format!("Authorization: Bearer {secret}\r\n"),
            Some(&pair_body)
        )
        .starts_with("HTTP/1.1 403")
    );
    let paired = http(&url, "/v1/pair", "", Some(&pair_body));
    assert!(paired.starts_with("HTTP/1.1 200"), "{paired}");
    let paired: serde_json::Value =
        serde_json::from_str(paired.split_once("\r\n\r\n").unwrap().1).unwrap();
    let push = paired["token"].as_str().unwrap();
    for wrong in [push, code.expose()] {
        assert!(
            http(
                &url,
                "/",
                &format!("Authorization: Bearer {wrong}\r\n"),
                None
            )
            .starts_with("HTTP/1.1 403")
        );
        assert!(http(&url, &format!("/?t={wrong}"), "", None).starts_with("HTTP/1.1 403"));
    }
    for wrong in [secret.as_str(), code.expose()] {
        assert!(
            http(
                &url,
                "/v1/push/status",
                &format!("Authorization: Bearer {wrong}\r\n"),
                Some("{}")
            )
            .starts_with("HTTP/1.1 401")
        );
    }
    let facts = serde_json::json!({"version":2,"hostname":"laptop","home":null,"proc_starts":{},"codex_locks":{},"repos":{},"repo_ids":{}}).to_string();
    let pushed = http(
        &url,
        "/v1/push/facts",
        &format!("Authorization: Bearer {push}\r\n"),
        Some(&facts),
    );
    assert!(pushed.starts_with("HTTP/1.1 200"), "{pushed}");
    assert!(
        f.dir()
            .join("machines/machine-6754a9c1e83f27b4/facts.json")
            .is_file()
    );
    assert!(
        http(
            &url,
            "/v1/pair",
            &format!("Authorization: Bearer {push}\r\n"),
            Some(&pair_body)
        )
        .starts_with("HTTP/1.1 403")
    );
    // Four slow Viewer bodies from the tunnel peer cannot consume its four
    // unauthenticated push slots. 100 Continue witnesses admission without sleeps.
    let mut held = Vec::new();
    for _ in 0..4 {
        let mut socket =
            std::net::TcpStream::connect(url.strip_prefix("http://").unwrap()).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        write!(socket, "POST /api/viewer/home HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {secret}\r\nContent-Length: 4096\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n", url.strip_prefix("http://").unwrap()).unwrap();
        let mut interim = Vec::new();
        while !interim.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            socket.read_exact(&mut byte).unwrap();
            interim.push(byte[0]);
        }
        assert!(
            String::from_utf8(interim)
                .unwrap()
                .starts_with("HTTP/1.1 100")
        );
        held.push(socket);
    }
    assert!(
        http(
            &url,
            "/v1/push/facts",
            &format!("Authorization: Bearer {push}\r\n"),
            Some(&facts)
        )
        .starts_with("HTTP/1.1 200")
    );
    drop(held);
    // Tokens and ID-bound cookies survive restarting the server, including a port change.
    let mut child = f.receiver.take().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    url = f.start_receiver_with(&["--public-url", "https://receiver.example"]);
    let page = http(&url, "/", &format!("Cookie: {cookie}\r\n"), None);
    assert!(page.starts_with("HTTP/1.1 200"), "{page}");
    let address = url.strip_prefix("http://").unwrap();
    let public_request = |host: &str, origin: &str, path: &str| {
        let mut socket = std::net::TcpStream::connect(address).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        write!(socket, "GET {path} HTTP/1.1\r\nHost: {host}\r\nOrigin: {origin}\r\nAuthorization: Bearer {secret}\r\nConnection: close\r\n\r\n").unwrap();
        let mut reply = String::new();
        socket.read_to_string(&mut reply).unwrap();
        reply
    };
    assert!(
        public_request("receiver.example", "https://receiver.example", "/")
            .starts_with("HTTP/1.1 200")
    );
    let secure_login = public_request(
        "receiver.example",
        "https://receiver.example",
        &format!("/?t={secret}"),
    );
    assert!(header(&secure_login, "Set-Cookie").contains("; Secure"));
    assert!(
        public_request("attacker.example", "https://attacker.example", "/")
            .starts_with("HTTP/1.1 403")
    );
    assert!(
        public_request("receiver.example", "https://attacker.example", "/")
            .starts_with("HTTP/1.1 403")
    );
    let created_public = semon()
        .args(["token", "--dir"])
        .arg(f.dir())
        .output()
        .unwrap();
    assert_ok(&created_public, "public read token");
    assert!(
        String::from_utf8(created_public.stdout)
            .unwrap()
            .contains("https://receiver.example/?t=")
    );
    let revoked = semon()
        .args(["token", "--revoke", &id, "--dir"])
        .arg(f.dir())
        .output()
        .unwrap();
    assert_ok(&revoked, "revoke read token");
    assert!(http(&url, "/", &format!("Cookie: {cookie}\r\n"), None).starts_with("HTTP/1.1 403"));
    assert!(
        http(
            &url,
            "/",
            &format!("Authorization: Bearer {secret}\r\n"),
            None
        )
        .starts_with("HTTP/1.1 403")
    );
    assert!(http(&url, &format!("/?t={secret}"), "", None).starts_with("HTTP/1.1 403"));
    let stored = fs::read_to_string(f.dir().join("enrollment/registry.json")).unwrap();
    assert!(stored.contains("revoked"));
}

#[test]
fn management_snapshot_write_scope_validation_and_append_order() {
    const INGEST: &str = "/v1/manage/snapshot";
    const DATA: &str = "/api/viewer/manage";
    let mut fixture = Fixture::new();
    let push = pair_fixture(&fixture.dir());
    let url = fixture.start_receiver();
    let token = |args: &[&str]| {
        let output = semon()
            .arg("token")
            .args(args)
            .arg("--dir")
            .arg(fixture.dir())
            .output()
            .unwrap();
        assert_ok(&output, "management token command");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let owner = token(&[]);
    let revoked = token(&["--snapshot"]);
    let listing = token(&["--list"]);
    assert!(!listing.contains(&revoked));
    let id = listing
        .lines()
        .find(|line| line.ends_with("\tsnapshot"))
        .unwrap()
        .split('\t')
        .next()
        .unwrap();
    token(&["--revoke", id]);
    assert!(
        token(&["--list"])
            .lines()
            .any(|line| line.starts_with(id) && line.ends_with("\ttrue\tsnapshot"))
    );
    let writer = token(&["--snapshot"]);
    fn bearer(secret: &str) -> String {
        format!("Authorization: Bearer {secret}\r\n")
    }
    let ingest = |secret: Option<&str>, body: &str, extra: &str| {
        let mut headers = secret.map(bearer).unwrap_or_default();
        headers.push_str(extra);
        http(&url, INGEST, &headers, Some(body))
    };
    let fixture_json = include_str!("../../../tests/ui/fixtures/manage-snapshot.json");
    let newest: serde_json::Value = serde_json::from_str(fixture_json).unwrap();
    let post = |body: &str| ingest(Some(&writer), body, "Content-Type: application/json\r\n");
    for denied in [
        None,
        Some(owner.as_str()),
        Some(push.as_str()),
        Some(revoked.as_str()),
    ] {
        assert!(
            ingest(denied, fixture_json, "Content-Type: application/json\r\n")
                .starts_with("HTTP/1.1 401")
        );
    }
    for route in ["/manage", DATA] {
        assert!(http(&url, route, "", None).starts_with("HTTP/1.1 403"));
        assert!(http(&url, route, &bearer(&writer), None).starts_with("HTTP/1.1 403"));
        assert!(http(&url, route, &bearer(&owner), None).starts_with("HTTP/1.1 200"));
    }
    assert!(
        http(&url, "/v1/push/status", &bearer(&writer), Some("{}")).starts_with("HTTP/1.1 401")
    );
    assert!(http(&url, INGEST, &bearer(&writer), None).starts_with("HTTP/1.1 405"));
    let read = || {
        let response = http(&url, DATA, &bearer(&owner), None);
        assert!(response.starts_with("HTTP/1.1 200"));
        assert!(
            response
                .to_ascii_lowercase()
                .contains("cache-control: no-store")
        );
        serde_json::from_str::<serde_json::Value>(response.split_once("\r\n\r\n").unwrap().1)
            .unwrap()
    };
    assert!(read()["snapshot"].is_null());
    assert!(
        ingest(Some(&writer), fixture_json, "Content-Type: text/plain\r\n")
            .starts_with("HTTP/1.1 415")
    );
    assert!(
        ingest(
            Some(&writer),
            fixture_json,
            "Content-Type: application/json\r\nContent-Encoding: gzip\r\n"
        )
        .starts_with("HTTP/1.1 415")
    );
    // Check the declared-size rejection without uploading any part of the body.
    use std::io::{Read, Write};
    let address = url.strip_prefix("http://").unwrap();
    let mut socket = std::net::TcpStream::connect(address).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    write!(socket, "POST {INGEST} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}\r\n", 256 * 1024 + 1, bearer(&writer)).unwrap();
    socket.shutdown(std::net::Shutdown::Write).unwrap();
    let mut oversized = String::new();
    socket.read_to_string(&mut oversized).unwrap();
    assert!(oversized.starts_with("HTTP/1.1 413"));
    for (pointer, value) in [
        ("/version", json!(2)),
        ("/generated_at", json!("2026-02-31T12:00:00Z")),
        ("/hosts/0/observed_at", json!("2016-12-31T23:59:60Z")),
        (
            "/decisions_today/0/link",
            json!("https://example.com/?%70assword=fixture"),
        ),
        (
            "/decisions_today/0/link",
            json!("https://example.com/#%70assword=fixture"),
        ),
        (
            "/decisions_today/0/link",
            json!("https://example.com/%70assword=fixture"),
        ),
        (
            "/hosts/0",
            json!(["host", 42, "ok", "2026-01-01T00:00:00Z"]),
        ),
        ("/generated_at", json!("2099-01-01T00:00:00Z")),
        ("/chief_pm_checked_at", json!("2026-01-01T12:00:00+00:00")),
        ("/hosts/0/gate", json!("warning")),
        (
            "/lanes/0/status/Next",
            json!("Finish fixture review · due 2026-02-31T17:00Z"),
        ),
        (
            "/lanes/0/status/Next",
            json!("Finish fixture review · due 2026-01-01T 7:00Z"),
        ),
        (
            "/lanes/0/status/Next",
            json!("Finish fixture review · due "),
        ),
        (
            "/decisions_waiting/0/question",
            json!("Bearer fixture-credential"),
        ),
        (
            "/decisions_waiting/0/question",
            json!("kXn6MwQ9VpL4Js2hUz3Nq5FcRs7Ta8BdYz"),
        ),
        (
            "/decisions_today/0/link",
            json!("https://owner:fixture@example.com/decision"),
        ),
        (
            "/decisions_today/0/id",
            newest["decisions_waiting"][0]["id"].clone(),
        ),
        ("/budgets/0/breakdown/0/agent", json!("missing-agent")),
    ] {
        let mut snapshot = newest.clone();
        *snapshot.pointer_mut(pointer).unwrap() = value;
        assert!(
            post(&snapshot.to_string()).starts_with("HTTP/1.1 400"),
            "{pointer}"
        );
    }
    for pointer in [
        "/decisions_today/0/link",
        "/lanes/0/status/Links",
        "/lanes/0/status/State-of-work",
        "/decisions_waiting/0/question",
    ] {
        for credential in [
            "https://example.com/?%70assword=fixture",
            "https://example.com/?password+:+fixture",
            "https://example.com/?%2570assword%253Dfixture",
        ] {
            let mut snapshot = newest.clone();
            *snapshot.pointer_mut(pointer).unwrap() = json!(credential);
            assert!(
                post(&snapshot.to_string()).starts_with("HTTP/1.1 400"),
                "{pointer}: {credential}"
            );
        }
    }
    for payload in [
        json!([
            1,
            newest["generated_at"],
            newest["chief_pm_checked_at"],
            newest["decisions_waiting"],
            newest["decisions_today"],
            newest["budgets"],
            newest["lanes"],
            newest["hosts"]
        ])
        .to_string(),
        "{}".to_owned(),
        format!(
            "{{\"version\":1,{}",
            fixture_json.trim_start().strip_prefix('{').unwrap()
        ),
        format!(
            "{{\"unknown\":0,{}",
            fixture_json.trim_start().strip_prefix('{').unwrap()
        ),
    ] {
        assert!(post(&payload).starts_with("HTTP/1.1 400"));
    }
    let mut missing = newest.clone();
    missing["budgets"][0]
        .as_object_mut()
        .unwrap()
        .remove("reset_at");
    assert!(post(&missing.to_string()).starts_with("HTTP/1.1 400"));
    assert!(!fixture.dir().join("manage-snapshots").exists());
    let accepted = post(fixture_json);
    assert!(accepted.starts_with("HTTP/1.1 204"));
    assert!(accepted.ends_with("\r\n\r\n"));
    assert_eq!(
        read()["snapshot"]["lanes"][1]["status"]["Next"],
        "Write the fixture notes",
        "the receiver preserves a milestone without a due time"
    );
    let store = fixture.dir().join("manage-snapshots");
    let first = fs::read_dir(&store)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let original = fs::read(&first).unwrap();
    let mut older = newest.clone();
    older["generated_at"] = json!("2026-01-01T16:29:00Z");
    assert!(post(&older.to_string()).starts_with("HTTP/1.1 204"));
    assert_eq!(read()["snapshot"], newest);
    let mut tied = newest;
    tied["hosts"][0]["temperature_c"] = json!(88);
    tied["decisions_today"][0]["link"] = json!("https://example.com/benign%20link");
    assert!(post(&tied.to_string()).starts_with("HTTP/1.1 204"));
    assert_eq!(read()["snapshot"], tied);
    assert_eq!(fs::read_dir(store).unwrap().count(), 3);
    assert_eq!(fs::read(first).unwrap(), original);
    let record: serde_json::Value = serde_json::from_slice(&original).unwrap();
    assert_ne!(record["credential_id"], writer);
    assert!(record["received_at"].as_str().unwrap().ends_with('Z'));
}
