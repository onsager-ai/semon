#![cfg(unix)]

use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    net::TcpListener,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::Path,
    process::{Command, Output, Stdio},
    thread,
};

use bush_search::schema::{self, Corpus, Cursor, Document};
use semon_push::{
    serve::{ServeOptions, Server},
    wire::sha256_hex,
};
use serde_json::{Value, json};

const TOKEN: &str = "fixture-fleet-bearer";
const HIDDEN: &str = "fixture private owner-only message";

fn semon(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_semon"));
    command
        .current_dir(root)
        .env("HOME", root)
        .env("XDG_STATE_HOME", root.join("state"))
        .env("SEMON_PRICING_REFRESH", "off");
    command
}

fn write_file(path: &Path, mode: u32, text: &str) {
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(path)
        .unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

fn success(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn receiver(root: &Path) -> String {
    let home = root.join("claude");
    let project = home.join("projects/fixture");
    fs::create_dir_all(&project).unwrap();
    let record = json!({
        "type": "user",
        "sessionId": "fixture-thread",
        "uuid": "fixture-event",
        "timestamp": "2026-01-01T00:00:00Z",
        "message": {"role": "user", "content": "A searchable fixture transcript"}
    });
    fs::write(project.join("fixture-thread.jsonl"), format!("{record}\n")).unwrap();
    let db_path = root.join("index/search.sqlite3");
    success(
        &semon(root)
            .args(["search-index", "--db"])
            .arg(&db_path)
            .arg("--local-claude-dir")
            .arg(home)
            .args([
                "--local-host",
                "fixture-host",
                "--once",
                "--thermal-sensor",
                "off",
            ])
            .output()
            .unwrap(),
    );

    let mut db = schema::open(&db_path).unwrap();
    schema::apply_batch(
        &mut db,
        &Cursor {
            source_id: "fixture-owner-source",
            host: "fixture-owner-host",
            source_kind: "owner_log",
            corpus: Corpus::OwnerLog,
            received_cursor: Some("1"),
            received_at_ms: Some(1),
            indexed_cursor: Some("1"),
            indexed_at_ms: Some(1),
            state: "ready",
        },
        &[Document {
            source_key: "fixture-owner-entry",
            kind: "owner_log",
            thread: None,
            repo: None,
            path_or_link: "fixture-owner-entry",
            authored_at_ms: Some(1),
            text: HIDDEN,
        }],
        &[],
    )
    .unwrap();
    drop(db);

    let config = root.join("search.json");
    write_file(&config, 0o600, &json!({
        "phase": "full",
        "db_path": db_path,
        "owner_log_db": root.join("owner-log.sqlite3"),
        "tokens": [{"id": "fixture-fleet", "sha256": sha256_hex(TOKEN.as_bytes()), "scopes": ["search:fleet"]}],
    }).to_string());
    let mut options = ServeOptions::new(root.join("received"));
    options.listen.set_port(0);
    let server = Server::bind(&options)
        .unwrap()
        .with_search(&config)
        .unwrap();
    let addr = server.local_addr().unwrap();
    thread::spawn(move || server.run());
    format!("http://{addr}")
}

fn cli_search(root: &Path, url: &str, token: &Path, args: &[&str]) -> Output {
    semon(root)
        .args(["query", "search", "--url", url, "--token-file"])
        .arg(token)
        .args(args)
        .output()
        .unwrap()
}

fn mcp_call(id: i64, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call",
        "params": {"name": "search", "arguments": arguments},
    })
}

#[test]
fn cli_and_mcp_search_the_receiver() {
    let fixture = tempfile::tempdir().unwrap();
    let url = receiver(fixture.path());
    let client = tempfile::tempdir().unwrap();
    let root = client.path();
    let token = root.join("token");
    write_file(&token, 0o600, &format!("{TOKEN}\n"));

    let output = cli_search(
        root,
        &url,
        &token,
        &[
            "searcha + fixture",
            "--json",
            "--kind",
            "user",
            "--host",
            "fixture-host",
            "--thread",
            "fixture-thread",
            "--since",
            "1767225600000",
            "--limit",
            "1",
        ],
    );
    success(&output);
    let hits: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(hits["total"], 1);
    assert_eq!(hits["hits"].as_array().unwrap().len(), 1);
    assert_eq!(hits["hits"][0]["thread"], "fixture-thread");
    assert_eq!(hits["hits"][0]["date"], "2026-01-01T00:00:00Z");
    assert!(
        hits["hits"][0]["snippet"]
            .as_str()
            .unwrap()
            .contains("searchable fixture")
    );
    assert!(hits["index_as_of"]["fixture-host"].is_string());
    let output = cli_search(root, &url, &token, &["searcha"]);
    success(&output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("Showing 1 of 1 hits"));

    let output = cli_search(root, &url, &token, &["--status", "--json"]);
    success(&output);
    let status: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(status["hosts"]["fixture-host"]["sources"][0]["indexed_cursor"].is_string());
    assert!(status["hosts"]["fixture-owner-host"].is_null());
    assert_eq!(status["zero_results"], 0);

    let output = cli_search(root, &url, &token, &["--status"]);
    success(&output);
    let status_text = String::from_utf8(output.stdout).unwrap();
    assert!(
        status_text.contains("Zero-result queries: 0"),
        "{status_text}"
    );
    assert!(
        status_text.contains("fixture-host  lag (seconds):"),
        "{status_text}"
    );
    let cursor = status["hosts"]["fixture-host"]["sources"][0]["indexed_cursor"]
        .as_str()
        .unwrap();
    assert!(
        status_text.contains(&format!("received: {cursor}  indexed: {cursor}")),
        "{status_text}"
    );

    let output = cli_search(
        root,
        &url,
        &token,
        &["fixture", "--scope", "fleet_and_owner_log", "--json"],
    );
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("403"), "{stderr}");
    assert!(!stderr.contains(HIDDEN));
    assert!(!stderr.contains(TOKEN));

    let mut child = semon(root)
        .args(["mcp", "--remote", &url, "--token-file"])
        .arg(&token)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        for request in [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            mcp_call(
                3,
                json!({"query":"searcha + fixture", "kind":"user", "host":"fixture-host", "thread":"fixture-thread", "since":1767225600000i64, "limit":1}),
            ),
            mcp_call(4, json!({"status":true})),
            mcp_call(5, json!({"query":"fixture", "harness":"claude"})),
            mcp_call(6, json!({"query":"fixture","scope":"fleet_and_owner_log"})),
        ] {
            writeln!(stdin, "{request}").unwrap();
        }
    }
    let output = child.wait_with_output().unwrap();
    success(&output);
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 6);
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-11-25");
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    let search = tools.iter().find(|tool| tool["name"] == "search").unwrap();
    assert_eq!(search["inputSchema"], semon_push::search_tool_schema());
    for (reply, expected) in [(&replies[2], hits), (&replies[3], status)] {
        let result = &reply["result"];
        assert_eq!(result["isError"], false);
        assert_eq!(result["structuredContent"], expected);
        let text: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, expected);
    }
    for (reply, code) in [
        (&replies[4], "invalid_argument"),
        (&replies[5], "scope_unavailable"),
    ] {
        assert_eq!(reply["result"]["isError"], true);
        let text = reply["result"]["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains(HIDDEN));
        assert!(!text.contains(TOKEN));
        let error: Value = serde_json::from_str(text).unwrap();
        assert_eq!(error["error"]["code"], code);
    }
    assert!(!root.join("search.sqlite3").exists());
}

#[test]
fn invalid_configuration_fails_before_http() {
    let client = tempfile::tempdir().unwrap();
    let root = client.path();
    let token = root.join("token");
    write_file(&token, 0o644, TOKEN);
    fs::set_permissions(&token, fs::Permissions::from_mode(0o644)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let cli = cli_search(root, &url, &token, &["fixture"]);
    let mcp = semon(root)
        .args(["mcp", "--remote", &url, "--token-file"])
        .arg(&token)
        .output()
        .unwrap();
    for output in [cli, mcp] {
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("private regular file"));
    }
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );

    let token = root.join("private-token");
    write_file(&token, 0o600, TOKEN);
    let output = cli_search(root, "http://example.com", &token, &["fixture"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("requires HTTPS"));
    let output = cli_search(root, &url, &token, &["fixture", "--status"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--status accepts only --scope"));
}
