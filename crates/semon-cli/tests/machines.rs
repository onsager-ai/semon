//! `semon sessions --machines DIR`: this machine's homes and the machines a
//! receiver wrote under `DIR/machines/`, through the `semon` binary. DIR is
//! only read; the window rules are the local ones.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};

static NEXT: AtomicU64 = AtomicU64::new(0);

/// `ago` before now, as an RFC 3339 UTC time.
fn ts(ago: Duration) -> String {
    let seconds = (SystemTime::now() - ago)
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let (days, rest) = (seconds.div_euclid(86_400), seconds.rem_euclid(86_400));
    // Days since 1970-01-01 to a civil date (proleptic Gregorian).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.000Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

const MINUTE: Duration = Duration::from_secs(60);
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

struct Root(PathBuf);

impl Root {
    /// This machine, `homebox`, with the Claude session `lane-home`; under
    /// `received/machines/`, `alpha` (facts, the Claude session
    /// `lane-alpha`) and `bravo` (no facts, the Codex run `lane-bravo`).
    /// The sessions ran minutes ago; bravo's run, `bravo_age` ago.
    fn new(bravo_age: Duration) -> Self {
        let root = Self(std::env::temp_dir().join(format!(
            "semon-machines-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )));
        root.write("proc/locks", "");
        root.write("proc/sys/kernel/hostname", "homebox\n");
        root.claude("claude", "lane-home");
        root.claude(
            "received/machines/machine-aaaaaaaaaaaaaaaa/claude",
            "lane-alpha",
        );
        root.write(
            "received/machines/machine-aaaaaaaaaaaaaaaa/facts.json",
            &json!({"version": 2, "hostname": "alpha", "home": null, "proc_starts": {},
                "codex_locks": {}, "repos": {}, "repo_ids": {}})
            .to_string(),
        );
        let codex = |time: String, kind: &str, payload: Value| {
            json!({"timestamp": time, "type": kind, "payload": payload}).to_string() + "\n"
        };
        root.write(
            "received/machines/machine-bbbbbbbbbbbbbbbb/codex/sessions/2026/09/24/rollout-lane-bravo.jsonl",
            &[
                codex(
                    ts(bravo_age + 3 * MINUTE),
                    "session_meta",
                    json!({"id": "lane-bravo", "cwd": "/work/proj", "originator": "codex_exec", "thread_source": "user"}),
                ),
                codex(
                    ts(bravo_age + 2 * MINUTE),
                    "response_item",
                    json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Fix the lexer"}]}),
                ),
                codex(
                    ts(bravo_age + MINUTE),
                    "response_item",
                    json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Fixed on bravo"}]}),
                ),
            ]
            .concat(),
        );
        root.write("received/enrollment/registry.json", &json!({
            "format": semon_sessions::received_registry::RECEIVER_FORMAT,
            "machines": [
                {"id": format!("machine-{}", "a".repeat(16)), "directory":"machine-aaaaaaaaaaaaaaaa", "owner_name":null},
                {"id": format!("machine-{}", "b".repeat(16)), "directory":"machine-bbbbbbbbbbbbbbbb", "owner_name":null}
            ]
        }).to_string());
        root
    }

    fn write(&self, relative: &str, content: &str) -> PathBuf {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    fn claude(&self, home: &str, sid: &str) -> PathBuf {
        let lines = [
            json!({"type": "user", "timestamp": ts(3 * MINUTE), "sessionId": sid,
                "cwd": "/work/proj", "origin": {"kind": "human"},
                "message": {"role": "user", "content": format!("Start {sid}")}}),
            json!({"type": "assistant", "timestamp": ts(2 * MINUTE), "sessionId": sid,
                "cwd": "/work/proj",
                "message": {"role": "assistant", "content": [{"type": "text", "text": format!("Done {sid}")}]}}),
        ];
        self.write(
            &format!("{home}/projects/-work-proj/{sid}.jsonl"),
            &lines.map(|line| format!("{line}\n")).concat(),
        )
    }

    fn dir(&self) -> String {
        self.0.join("received").to_string_lossy().into_owned()
    }

    fn semon(&self, args: &[&str]) -> Output {
        let home = |path: &str| self.0.join(path).to_string_lossy().into_owned();
        Command::new(env!("CARGO_BIN_EXE_semon"))
            .args(args)
            .args(["--claude-home", &home("claude")])
            .args(["--codex-home", &home("codex")])
            .args(["--proc-root", &home("proc")])
            .args(["--cache", &home("state/index.json")])
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.semon(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn overview(&self, local: bool) -> Value {
        let options = semon_sessions::Options {
            claude_home: self.0.join("claude"),
            codex_home: self.0.join("codex"),
            copilot_home: self.0.join("copilot"),
            proc_root: self.0.join("proc"),
            cache: self.0.join("state/index.json"),
            all: true,
            ..Default::default()
        };
        let received = semon_sessions::ReceivedMachines::new(self.0.join("received"), &options);
        let local = if local {
            vec![(String::new(), options)]
        } else {
            Vec::new()
        };
        let core = semon_sessions::ViewerCore::with_received(local, received);
        let reply = core.respond("GET", "/api/viewer/home", "", None);
        assert_eq!(reply.status, 200);
        core.close();
        serde_json::from_slice(&reply.body).unwrap()
    }

    /// Everything under DIR, links not followed.
    fn received(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    out.insert(path.clone(), b"/".to_vec());
                    walk(&path, out);
                } else {
                    out.insert(path.clone(), fs::read(&path).unwrap_or_default());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.0.join("received"), &mut out);
        out
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn machine_ids(overview: &Value) -> Vec<&str> {
    overview["machines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|machine| machine["label"].as_str().unwrap())
        .collect()
}

/// Each tree root's id, with its machine.
fn roots(tree: &Value) -> BTreeMap<String, String> {
    tree["roots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|root| {
            (
                root["id"].as_str().unwrap().to_owned(),
                root["machine"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[test]
fn machines_shows_this_machine_and_every_received_one_and_only_reads_dir() {
    let root = Root::new(MINUTE);
    let dir = root.dir();
    let dir = dir.as_str();
    let before = root.received();

    let output = root.semon(&["sessions", "--json", "--all", "--machines", dir]);
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("received machine machine-bbbbbbbbbbbbbbbb") && stderr.contains("offline"),
        "{stderr}"
    );
    let overview = root.overview(true);
    assert_eq!(
        machine_ids(&overview),
        ["homebox", "alpha", "machine-bbbbbbbbbbbbbbbb"]
    );
    assert_eq!(overview["machines"][1]["up"], true);
    assert_eq!(overview["machines"][2]["up"], false);
    let tree: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(tree["schema_version"], 1);
    let expected: BTreeMap<String, String> = [
        ("lane-home", "homebox"),
        ("lane-alpha", "alpha"),
        ("lane-bravo", "machine-bbbbbbbbbbbbbbbb"),
    ]
    .into_iter()
    .map(|(sid, machine)| (sid.to_owned(), machine.to_owned()))
    .collect();
    assert_eq!(roots(&tree), expected);

    // --no-local leaves this machine out.
    let tree = root.json(&[
        "sessions",
        "--json",
        "--all",
        "--machines",
        dir,
        "--no-local",
    ]);
    let overview = root.overview(false);
    assert_eq!(
        machine_ids(&overview),
        ["alpha", "machine-bbbbbbbbbbbbbbbb"]
    );
    assert!(!roots(&tree).contains_key("lane-home"));
    assert_eq!(roots(&tree).len(), 2);

    // DIR is only read: the reader's own files go beside the cache.
    assert_eq!(root.received(), before);
    assert!(
        root.0
            .join("state/analytics-store/received-indexes")
            .is_dir()
    );
    assert!(!root.0.join("state/received").exists());
}

#[test]
fn received_machines_keep_the_local_window_rules() {
    // bravo's run was last written to three days ago.
    let root = Root::new(3 * DAY);
    let dir = root.dir();
    let dir = dir.as_str();
    let old = SystemTime::now() - 3 * DAY;
    fs::File::options()
        .append(true)
        .open(
            root.0
                .join("received/machines/machine-bbbbbbbbbbbbbbbb/codex/sessions/2026/09/24/rollout-lane-bravo.jsonl"),
        )
        .unwrap()
        .set_modified(old)
        .unwrap();
    let recent = roots(&root.json(&["sessions", "--json", "--since", "1d", "--machines", dir]));
    assert!(recent.contains_key("lane-home") && recent.contains_key("lane-alpha"));
    assert!(!recent.contains_key("lane-bravo"), "{recent:?}");
    let all = roots(&root.json(&["sessions", "--json", "--all", "--machines", dir]));
    assert_eq!(
        all.get("lane-bravo").map(String::as_str),
        Some("machine-bbbbbbbbbbbbbbbb")
    );
}

#[test]
fn machines_flags_are_checked() {
    let root = Root::new(MINUTE);
    let dir = root.dir();
    let dir = dir.as_str();
    for (args, message) in [
        (
            vec!["sessions", "--machines", dir],
            "--machines works with --serve or --json",
        ),
        (
            vec!["sessions", "--json", "--watch", "--machines", dir],
            "--machines works with --serve or --json",
        ),
        (
            vec!["sessions", "--json", "--no-local"],
            "--no-local requires --machines",
        ),
        (
            vec!["sessions", "--json", "--machine", dir, "--machines", dir],
            "--machine and --machines are exclusive",
        ),
    ] {
        let output = root.semon(&args);
        assert!(!output.status.success(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(message),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    // Nothing to show at all is an error, not an empty native tree.
    let empty = root.0.join("empty").to_string_lossy().into_owned();
    let output = root.semon(&[
        "sessions",
        "--json",
        "--machines",
        empty.as_str(),
        "--no-local",
    ]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("re-enroll"));
}

#[test]
fn unrecorded_machine_is_refused_while_other_sources_remain_visible() {
    let root = Root::new(MINUTE);
    root.claude(
        "received/machines/machine-cccccccccccccccc/claude",
        "retained",
    );
    let before = root.received();
    let output = root.semon(&["sessions", "--json", "--all", "--machines", &root.dir()]);
    assert!(output.status.success());
    let tree: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(tree["roots"].as_array().unwrap().len(), 3);
    assert!(String::from_utf8_lossy(&output.stderr).contains("re-enroll"));
    assert_eq!(root.received(), before);
}

#[test]
fn shared_owner_names_group_display_but_keep_machine_sources() {
    let root = Root::new(MINUTE);
    root.write("received/enrollment/registry.json", &json!({
        "format": semon_sessions::received_registry::RECEIVER_FORMAT,
        "machines": [
            {"id":format!("machine-{}", "a".repeat(16)), "directory":"machine-aaaaaaaaaaaaaaaa", "owner_name":"Work"},
            {"id":format!("machine-{}", "b".repeat(16)), "directory":"machine-bbbbbbbbbbbbbbbb", "owner_name":"Work"}
        ]
    }).to_string());
    root.claude(
        "received/machines/machine-aaaaaaaaaaaaaaaa/claude",
        "shared",
    );
    root.claude(
        "received/machines/machine-bbbbbbbbbbbbbbbb/claude",
        "shared",
    );
    let tree = root.json(&[
        "sessions",
        "--json",
        "--all",
        "--machines",
        &root.dir(),
        "--no-local",
    ]);
    let rows = tree["roots"].as_array().unwrap();
    assert_eq!(rows.len(), 3); // Existing tree drop remains until PR1b.
    assert!(rows.iter().all(|row| row["machine"] == "Work"));
    let options = semon_sessions::Options {
        cache: root.0.join("group-test/index.json"),
        all: true,
        ..Default::default()
    };
    let core = semon_sessions::ViewerCore::with_received(
        vec![],
        semon_sessions::ReceivedMachines::new(root.0.join("received"), &options),
    );
    for source in ["machine-aaaaaaaaaaaaaaaa", "machine-bbbbbbbbbbbbbbbb"] {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let query = format!("machine={source}");
        loop {
            let reply = core.respond("GET", "/api/sessions", &query, None);
            assert_eq!(
                reply.status,
                200,
                "{source}: {}",
                String::from_utf8_lossy(&reply.body)
            );
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            if body["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["key"] == "shared")
            {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "{source}: {body}");
            std::thread::park_timeout(Duration::from_millis(10));
        }
        let reply = core.respond("GET", "/api/sessions", &format!("{query}&sid=shared"), None);
        assert_eq!(
            reply.status,
            200,
            "{source}: {}",
            String::from_utf8_lossy(&reply.body)
        );
        let body: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(body["machine"], source);
        assert_eq!(body["items"][0]["key"], "shared");
    }
    core.close();
    let overview = root.overview(false);
    assert_eq!(machine_ids(&overview), ["Work", "Work"]);
    assert_ne!(
        overview["machines"][0]["key"],
        overview["machines"][1]["key"]
    );
}
