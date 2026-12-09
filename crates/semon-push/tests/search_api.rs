#![cfg(unix)]

use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    net::{Shutdown, SocketAddr, TcpStream},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

use bush_search::{
    owner_log::{OwnerLogOptions, OwnerLogReader},
    query::{SearchScope, record_query_stat, replace_aliases},
    schema::{self, Corpus, Cursor, Document},
    transcripts::{IndexOptions, index_pass},
};
use rusqlite::Connection;
use semon_push::{
    pairing::display_code,
    read_token,
    serve::{Limits, ServeOptions, Server},
    simple_pair,
    wire::{Append, base64_encode, head_sha256},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const FLEET: &str = "fixture-fleet-bearer";
const OWNER: &str = "fixture-owner-bearer";
const OWNER_ONLY: &str = "fixture-owner-only-bearer";
const TIMEOUT: Duration = Duration::from_secs(10);

struct Fixture {
    root: PathBuf,
    db: PathBuf,
    owner_db: PathBuf,
    config: PathBuf,
    received: PathBuf,
}

impl Fixture {
    fn new(phase: Option<&str>) -> Self {
        let mut suffix = [0; 8];
        getrandom::fill(&mut suffix).unwrap();
        let root = std::env::temp_dir().join(format!("semon-search-test-{}", hex::encode(suffix)));
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let db = root.join("index/search.sqlite3");
        let owner_db = root.join("owner-log.sqlite3");
        let config = root.join("search.json");
        let received = root.join("received");
        let grant = |id, token: &str, scopes| json!({"id": id, "sha256": hex::encode(Sha256::digest(token.as_bytes())), "scopes": scopes});
        let mut content = json!({
            "db_path": db,
            "tokens": [
                grant("fixture-fleet", FLEET, vec!["search:fleet"]),
                grant("fixture-owner", OWNER, vec!["search:fleet", "search:owner_log"]),
                grant("fixture-owner-only", OWNER_ONLY, vec!["search:owner_log"]),
            ],
        });
        if let Some(phase) = phase {
            content["phase"] = json!(phase);
        }
        if phase == Some("full") {
            content["owner_log_db"] = json!(owner_db);
            let source = Connection::open(&owner_db).unwrap();
            source
                .execute_batch(semon_sessions::owner_log::OWNER_LOG_SCHEMA)
                .unwrap();
            drop(source);
            let mut index = schema::open(&db).unwrap();
            OwnerLogReader::new()
                .index(
                    &mut index,
                    &OwnerLogOptions {
                        db_path: Some(owner_db.clone()),
                        ..OwnerLogOptions::default()
                    },
                )
                .unwrap();
        }
        write_config(&config, &content);
        Self {
            root,
            db,
            owner_db,
            config,
            received,
        }
    }

    fn server(&self) -> Server {
        let mut options = ServeOptions::new(&self.received);
        options.listen.set_port(0);
        Server::bind(&options).unwrap().with_limits(Limits {
            body: Duration::from_secs(30),
            ..Limits::default()
        })
    }

    fn start(&self) -> SocketAddr {
        start(self.server().with_search(&self.config).unwrap())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_config(path: &Path, value: &Value) {
    let file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    serde_json::to_writer(file, value).unwrap();
}

fn start(server: Server) -> SocketAddr {
    let addr = server.local_addr().unwrap();
    thread::spawn(move || server.run());
    addr
}

struct Reply {
    status: u16,
    headers: String,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        assert!(self.headers.contains("Content-Type: application/json"));
        assert!(self.headers.contains("Cache-Control: no-store"));
        serde_json::from_str(&self.body).unwrap()
    }
}

fn connect(addr: SocketAddr) -> TcpStream {
    let socket = TcpStream::connect(addr).unwrap();
    socket.set_read_timeout(Some(TIMEOUT)).unwrap();
    socket
}

fn response(mut socket: TcpStream) -> Reply {
    socket.shutdown(Shutdown::Write).unwrap();
    let mut raw = String::new();
    socket.read_to_string(&mut raw).unwrap();
    let (headers, body) = raw.split_once("\r\n\r\n").unwrap();
    let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
    Reply {
        status,
        headers: headers.to_owned(),
        body: body.to_owned(),
    }
}

fn request(addr: SocketAddr, method: &str, path: &str, headers: &str, body: &str) -> Reply {
    let mut socket = connect(addr);
    write!(
        socket,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n{headers}\r\n{body}",
    )
    .unwrap();
    response(socket)
}

fn get(addr: SocketAddr, query: &str, token: &str) -> Reply {
    request(
        addr,
        "GET",
        &format!("/api/search?{query}"),
        &format!("Authorization: Bearer {token}\r\n"),
        "",
    )
}

fn post(addr: SocketAddr, path: &str, token: &str, body: &Value) -> Reply {
    let body = body.to_string();
    let mut headers = format!(
        "Content-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    if !token.is_empty() {
        headers.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    request(addr, "POST", path, &headers, &body)
}

fn rpc(addr: SocketAddr, token: &str, method: &str, params: Value) -> Value {
    let reply = post(
        addr,
        "/mcp",
        token,
        &json!({"jsonrpc": "2.0", "id": 5, "method": method, "params": params}),
    );
    assert_eq!(reply.status, 200);
    let result = reply.json();
    assert_eq!(result["jsonrpc"], "2.0");
    assert_eq!(result["id"], 5);
    result
}

fn source<'a>(id: &'a str, host: &'a str, corpus: Corpus, at: i64) -> Cursor<'a> {
    Cursor {
        source_id: id,
        host,
        source_kind: if corpus == Corpus::Fleet {
            "transcript"
        } else {
            "owner_log"
        },
        corpus,
        received_cursor: Some("generation:20"),
        received_at_ms: Some(at + 1000),
        indexed_cursor: Some("generation:10"),
        indexed_at_ms: Some(at),
        state: if corpus == Corpus::Fleet {
            "pending"
        } else {
            "ready"
        },
    }
}

fn document<'a>(key: &'a str, kind: &'a str, text: &'a str, at: i64) -> Document<'a> {
    Document {
        source_key: key,
        kind,
        thread: Some("thread-fixture"),
        repo: Some("fixture/repo"),
        path_or_link: key,
        authored_at_ms: Some(at),
        text,
    }
}

fn insert_owner(db: &Connection, private: i64) {
    db.execute(
        "INSERT INTO owner_log_entries
        (entry_id, source_machine, source_host, source_env_id, thread_id, kind, item_id,
         link, authored_at, authored_at_ms, captured_at, text, sha256, is_private)
        VALUES ('owner-entry', 'machine', 'owner-host', 'env', 'owner-thread', 'message',
                'item', 'owner-link', '2026-01-01T00:00:00Z', 1767225600000,
                '2026-01-01T00:00:00Z', 'uniqueownerfreshnessneedle', 'digest', ?1)",
        [private],
    )
    .unwrap();
}

fn index_owner(fixture: &Fixture) {
    let mut db = schema::open(&fixture.db).unwrap();
    OwnerLogReader::new()
        .index(
            &mut db,
            &OwnerLogOptions {
                db_path: Some(fixture.owner_db.clone()),
                ..OwnerLogOptions::default()
            },
        )
        .unwrap();
}

#[test]
fn hidden_mutations_leave_fleet_wire_results_byte_identical() {
    let fixture = Fixture::new(Some("full"));
    let mut db = schema::open(&fixture.db).unwrap();
    let fleet = source("fleet-source", "shared-host", Corpus::Fleet, 100);
    let owner = source("owner-source", "shared-host", Corpus::OwnerLog, 50);
    let hidden = source("hidden-source", "hidden-host", Corpus::OwnerLog, 60);
    schema::apply_batch(
        &mut db,
        &fleet,
        &[
            document("fleet-a", "assistant", "rare singular common common", 10),
            document("fleet-b", "assistant", "rare common different length", 20),
            document(
                "fleet-c",
                "assistant",
                "common text with a much longer document",
                30,
            ),
        ],
        &[],
    )
    .unwrap();
    replace_aliases(&mut db, &[("unusual", "rare")]).unwrap();
    record_query_stat(&mut db, SearchScope::Fleet, 0, 1, true).unwrap();
    record_query_stat(&mut db, SearchScope::FleetAndOwnerLog, 0, 1, true).unwrap();
    let addr = fixture.start();
    let snapshot = || {
        [
            "q=unusual",
            "q=singular",
            "q=common&host=shared-host&kind=assistant&thread=thread-fixture&repo=fixture%2Frepo&since=20&limit=1",
        ]
        .map(|query| {
            let reply = get(addr, query, FLEET);
            assert_eq!(reply.status, 200);
            reply.body
        })
    };
    let status = get(addr, "status=1", FLEET);
    assert_eq!(status.status, 200);
    let status = status.json();
    assert_eq!(status["zero_results"], 1);
    assert_eq!(status["hosts"]["shared-host"]["lag_secs"], 1);
    assert_eq!(
        status["hosts"]["shared-host"]["sources"][0]["state"],
        "pending"
    );

    let before = snapshot();
    let wire: Value = serde_json::from_str(&before[2]).unwrap();
    assert_eq!(wire["total"], 2);
    assert_eq!(wire["hits"].as_array().unwrap().len(), 1);
    assert_eq!(
        wire["index_as_of"]["shared-host"],
        "1970-01-01T00:00:00.100Z"
    );
    let hit = wire["hits"][0].as_object().unwrap();
    let fields = [
        "date",
        "host",
        "kind",
        "path_or_link",
        "score",
        "snippet",
        "thread",
    ];
    assert_eq!(hit.len(), fields.len());
    assert!(fields.iter().all(|field| hit.contains_key(*field)));
    assert!(hit["score"].is_number());

    schema::apply_batch(
        &mut db,
        &owner,
        &[document(
            "hidden-a",
            "owner_log",
            "rare singular hiddenonly",
            60,
        )],
        &[],
    )
    .unwrap();
    schema::apply_batch(
        &mut db,
        &hidden,
        &[document(
            "hidden-b",
            "owner_log",
            "common rare hiddenonly",
            70,
        )],
        &[],
    )
    .unwrap();
    assert_eq!(snapshot(), before);
    assert_eq!(get(addr, "status=1", FLEET).json(), status);

    let longer = format!("rare rare common{}", " filler".repeat(100));
    schema::apply_batch(
        &mut db,
        &owner,
        &[
            document("hidden-a", "owner_log", &longer, 65),
            document("hidden-c", "owner_log", "separate unrelated text", 75),
        ],
        &[],
    )
    .unwrap();
    assert_eq!(snapshot(), before);
    assert_eq!(get(addr, "q=hiddenonly", FLEET).json()["total"], 0);
    assert_eq!(
        get(addr, "status=1&scope=fleet_and_owner_log", FLEET).status,
        403
    );
    let authorized = get(addr, "q=hiddenonly&scope=fleet_and_owner_log", OWNER).json();
    assert_eq!(authorized["total"], 1);
    assert_eq!(authorized["hits"][0]["path_or_link"], "hidden-b");
    let owner_status = get(addr, "status=1&scope=fleet_and_owner_log", OWNER).json();
    assert_eq!(
        owner_status["hosts"]["shared-host"]["sources"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(owner_status["hosts"].get("hidden-host").is_some());
    assert_eq!(owner_status["zero_results"], 1);
    assert_eq!(get(addr, "status=1", FLEET).json()["zero_results"], 2);
    assert_eq!(get(addr, "status=1", OWNER_ONLY).status, 403);
    assert_eq!(
        get(addr, "q=common&scope=fleet_and_owner_log", FLEET).status,
        403
    );

    schema::apply_batch(&mut db, &owner, &[], &["hidden-a", "hidden-c"]).unwrap();
    schema::apply_batch(&mut db, &hidden, &[], &["hidden-b"]).unwrap();
    assert_eq!(snapshot(), before);
    assert_eq!(
        get(addr, "status=1", FLEET).json()["hosts"],
        status["hosts"]
    );
    let disk = db
        .query_row("SELECT sum(queries) FROM query_stats", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    assert_eq!(
        disk, 2,
        "the receiver must never write query stats to SQLite"
    );
}

#[test]
fn unavailable_owner_log_blocks_combined_scope_but_not_fleet_scope() {
    let fixture = Fixture::new(Some("full"));
    let mut db = schema::open(&fixture.db).unwrap();
    let fleet = source("fleet-source", "shared-host", Corpus::Fleet, 100);
    let owner = source("owner-source", "shared-host", Corpus::OwnerLog, 50);
    schema::apply_batch(
        &mut db,
        &fleet,
        &[document("fleet-a", "assistant", "fixture query", 10)],
        &[],
    )
    .unwrap();
    schema::apply_batch(
        &mut db,
        &owner,
        &[document("owner-a", "owner_log", "fixture query", 20)],
        &[],
    )
    .unwrap();
    db.execute(
        "UPDATE source_cursors SET state='unavailable' WHERE source_id='owner-source'",
        [],
    )
    .unwrap();
    drop(db);

    let addr = fixture.start();
    assert_eq!(get(addr, "q=fixture", FLEET).status, 200);
    assert_eq!(
        get(addr, "q=fixture&scope=fleet_and_owner_log", OWNER).status,
        503
    );
}

#[test]
fn live_owner_log_privacy_flip_blocks_combined_search_until_reconciled() {
    let fixture = Fixture::new(Some("full"));
    insert_owner(&Connection::open(&fixture.owner_db).unwrap(), 0);
    index_owner(&fixture);
    let addr = fixture.start();
    let combined = "q=uniqueownerfreshnessneedle&scope=fleet_and_owner_log";
    let first = get(addr, combined, OWNER);
    assert_eq!(first.status, 200);
    assert_eq!(first.json()["total"], 1);

    Connection::open(&fixture.owner_db)
        .unwrap()
        .execute(
            "UPDATE owner_log_entries SET is_private=1 WHERE entry_id='owner-entry'",
            [],
        )
        .unwrap();
    let stale = get(addr, combined, OWNER);
    assert_eq!(stale.status, 503);
    assert!(!stale.body.contains("uniqueownerfreshnessneedle"));
    let mcp = rpc(
        addr,
        OWNER,
        "tools/call",
        json!({
            "name": "search", "arguments": {"query": "uniqueownerfreshnessneedle", "scope": "fleet_and_owner_log"}
        }),
    );
    assert_eq!(mcp["error"]["code"], -32603);
    let status = get(addr, "status=1&scope=fleet_and_owner_log", OWNER).json();
    assert_eq!(
        status["hosts"]["owner_log"]["sources"][0]["state"],
        "unavailable"
    );
    assert!(status["hosts"]["owner_log"]["sources"][0]["lag_secs"].is_null());
    assert!(status["hosts"]["owner_log"]["index_as_of"].is_null());
    assert_eq!(get(addr, "status=1&scope=fleet", OWNER).status, 200);
    let mcp_status = rpc(
        addr,
        OWNER,
        "tools/call",
        json!({
            "name": "search", "arguments": {"status": true, "scope": "fleet_and_owner_log"}
        }),
    );
    assert_eq!(
        mcp_status["result"]["structuredContent"]["hosts"]["owner_log"]["sources"][0]["state"],
        "unavailable"
    );
    assert_eq!(
        get(addr, "q=uniqueownerfreshnessneedle&scope=fleet", OWNER).status,
        200
    );
    assert_eq!(get(addr, "status=1", OWNER).status, 200);

    index_owner(&fixture);
    let reconciled = get(addr, combined, OWNER);
    assert_eq!(reconciled.status, 200);
    assert_eq!(reconciled.json()["total"], 0);
}

#[test]
fn live_owner_log_delete_marks_status_unavailable_until_reindexed() {
    let fixture = Fixture::new(Some("full"));
    insert_owner(&Connection::open(&fixture.owner_db).unwrap(), 0);
    index_owner(&fixture);
    let addr = fixture.start();
    Connection::open(&fixture.owner_db)
        .unwrap()
        .execute(
            "DELETE FROM owner_log_entries WHERE entry_id='owner-entry'",
            [],
        )
        .unwrap();
    let stale = get(addr, "status=1&scope=fleet_and_owner_log", OWNER).json();
    assert_eq!(
        stale["hosts"]["owner_log"]["sources"][0]["state"],
        "unavailable"
    );
    assert!(stale["hosts"]["owner_log"]["index_as_of"].is_null());
    assert_eq!(get(addr, "status=1&scope=fleet", OWNER).status, 200);
    index_owner(&fixture);
    let current = get(addr, "status=1&scope=fleet_and_owner_log", OWNER).json();
    assert_eq!(
        current["hosts"]["owner_log"]["sources"][0]["state"],
        "ready"
    );
}

#[test]
fn live_memory_policy_change_fails_closed_until_reindexed() {
    use bush_search::memory::{MemoryOptions, index_memory};

    let fixture = Fixture::new(Some("full"));
    let policy_dir = fixture.root.join("private-policy");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&policy_dir)
        .unwrap();
    let policy_path = policy_dir.join("search-policy.json");
    let policy_json = json!({"version":1,"default_scope":"deny","rules":[
        {"origin":"machine-a","harness":"claude","project":"project-a","scope":"fleet"}
    ]});
    fs::write(&policy_path, policy_json.to_string()).unwrap();
    fs::set_permissions(&policy_path, fs::Permissions::from_mode(0o600)).unwrap();
    let mut config: Value = serde_json::from_slice(&fs::read(&fixture.config).unwrap()).unwrap();
    config["memory_policy"] = json!(policy_path);
    write_config(&fixture.config, &config);

    let memory_root = fixture.root.join("memory-received");
    let memory_dir = memory_root.join("machines/machine-a/memory");
    fs::create_dir_all(memory_dir.join("claude/project-a")).unwrap();
    let contents = b"unique memory policy needle";
    fs::write(memory_dir.join("claude/project-a/MEMORY.md"), contents).unwrap();
    fs::write(memory_dir.join("manifest.json"), json!({"version":1,"generated_at":"2026-12-09T00:00:00Z","redactor_version":1,"entries":[{"path":"claude/project-a/MEMORY.md","sha256":hex::encode(Sha256::digest(contents)),"bytes":contents.len(),"mtime_ms":1}]}).to_string()).unwrap();
    let mut db = schema::open(&fixture.db).unwrap();
    index_memory(
        &mut db,
        &MemoryOptions {
            policy_path: Some(policy_path.clone()),
            received_dir: Some(memory_root.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let transcript = source("transcript-fixture", "fixture-host", Corpus::Fleet, 10);
    schema::apply_batch(
        &mut db,
        &transcript,
        &[document(
            "transcript-fixture",
            "assistant",
            "unique transcript policy needle",
            1,
        )],
        &[],
    )
    .unwrap();
    db.execute("INSERT INTO source_cursors(source_id,host,source_kind,scope,state,received_cursor,indexed_cursor) VALUES('owner-ready','owner-host','owner_log','owner_log','ready','ready','ready')", []).unwrap();
    drop(db);

    let addr = fixture.start();
    assert_eq!(
        get(addr, "q=unique&kind=memory&scope=fleet", FLEET).status,
        200
    );
    assert_eq!(
        get(
            addr,
            "q=unique&kind=memory&scope=fleet_and_owner_log",
            OWNER
        )
        .status,
        200
    );
    let db = schema::open(&fixture.db).unwrap();
    db.execute("INSERT INTO source_cursors(source_id,host,source_kind,scope,state) VALUES('owner-memory-unavailable','machine-a','memory','owner_log','unavailable')", []).unwrap();
    drop(db);
    assert_eq!(
        get(addr, "status=1", FLEET).json()["hosts"]["machine-a"]["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["scope"] == "fleet" && s["source_kind"] == "memory")
            .unwrap()["state"],
        "ready",
    );
    assert!(get(addr, "status=1", FLEET).json()["hosts"]["machine-a"]["index_as_of"].is_number());
    let mcp = rpc(
        addr,
        OWNER,
        "tools/call",
        json!({"name":"search","arguments":{"query":"unique","kind":"memory","scope":"fleet"}}),
    );
    assert!(
        mcp["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("unique memory policy needle")
    );

    // A valid edit that changes the fleet grant fails closed until reindexing.
    let changed_policy = json!({"version":1,"default_scope":"deny","rules":[
        {"origin":"machine-a","harness":"claude","project":"project-a","scope":"deny"}
    ]});
    fs::write(&policy_path, changed_policy.to_string()).unwrap();
    assert_eq!(
        get(addr, "q=unique&kind=memory&scope=fleet", FLEET).status,
        503
    );
    let mixed = get(addr, "q=unique&scope=fleet", FLEET);
    assert_eq!(mixed.status, 200);
    assert_eq!(mixed.json()["total"], 1);
    assert!(mixed.json()["index_as_of"].get("machine-a").is_none());
    fs::write(&policy_path, policy_json.to_string()).unwrap();
    let mut db = schema::open(&fixture.db).unwrap();
    index_memory(
        &mut db,
        &MemoryOptions {
            policy_path: Some(policy_path.clone()),
            received_dir: Some(memory_root.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    drop(db);

    fs::write(&policy_path, b"broken").unwrap();
    assert_eq!(
        get(addr, "q=unique&kind=memory&scope=fleet", FLEET).status,
        503
    );
    assert_eq!(
        get(
            addr,
            "q=unique&kind=memory&scope=fleet_and_owner_log",
            OWNER
        )
        .status,
        503
    );
    let mixed = get(addr, "q=unique&scope=fleet", FLEET);
    assert_eq!(mixed.status, 200);
    assert_eq!(mixed.json()["total"], 1);
    let mcp = rpc(
        addr,
        OWNER,
        "tools/call",
        json!({"name":"search","arguments":{"query":"unique","kind":"memory","scope":"fleet_and_owner_log"}}),
    );
    assert_eq!(mcp["error"]["code"], -32603);
    let status = get(addr, "status=1", FLEET).json();
    assert_eq!(
        status["hosts"]["machine-a"]["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["source_kind"] == "memory")
            .unwrap()["state"],
        "unavailable"
    );
    assert_eq!(status["hosts"]["machine-a"]["lag_secs"], Value::Null);
    assert_eq!(status["hosts"]["machine-a"]["index_as_of"], Value::Null);

    fs::write(&policy_path, policy_json.to_string()).unwrap();
    let mut db = schema::open(&fixture.db).unwrap();
    index_memory(
        &mut db,
        &MemoryOptions {
            policy_path: Some(policy_path.clone()),
            received_dir: Some(memory_root.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        get(addr, "q=unique&kind=memory&scope=fleet", FLEET).status,
        200
    );

    config.as_object_mut().unwrap().remove("memory_policy");
    write_config(&fixture.config, &config);
    let mut options = ServeOptions::new(fixture.root.join("received-no-policy"));
    options.listen.set_port(0);
    let no_policy_addr = start(
        Server::bind(&options)
            .unwrap()
            .with_search(&fixture.config)
            .unwrap(),
    );
    assert_eq!(
        get(no_policy_addr, "q=unique&kind=memory&scope=fleet", FLEET).status,
        503
    );
    assert_eq!(
        get(no_policy_addr, "q=unique&scope=fleet", FLEET).json()["total"],
        1
    );
}

#[test]
fn full_configuration_requires_nonempty_owner_log_path() {
    let fixture = Fixture::new(None);
    let original: Value = serde_json::from_slice(&fs::read(&fixture.config).unwrap()).unwrap();
    for path in [None, Some("")] {
        let mut config = original.clone();
        config["phase"] = json!("full");
        if let Some(path) = path {
            config["owner_log_db"] = json!(path);
        }
        write_config(&fixture.config, &config);
        assert!(fixture.server().with_search(&fixture.config).is_err());
    }
}

#[test]
fn phase_one_refuses_owner_scope_before_opening_the_database() {
    for phase in [None, Some("fleet_only")] {
        let fixture = Fixture::new(phase);
        let addr = fixture.start();
        assert_eq!(
            get(addr, "q=fixture&scope=fleet_and_owner_log", OWNER).status,
            403
        );
        assert_eq!(
            get(addr, "status=1&scope=fleet_and_owner_log", OWNER).status,
            403
        );
        let owner = rpc(
            addr,
            OWNER,
            "tools/call",
            json!({
                "name": "search", "arguments": {"status": true, "scope": "fleet_and_owner_log"}
            }),
        );
        assert_eq!(owner["error"]["code"], -32003);
        assert_eq!(get(addr, "q=fixture", OWNER).status, 503);
        assert!(!fixture.db.exists());
    }
}

#[test]
fn configuration_rejects_unknown_fields_scopes_and_unsafe_files() {
    let fixture = Fixture::new(None);
    let content: Value = serde_json::from_slice(&fs::read(&fixture.config).unwrap()).unwrap();
    for (pointer, bad) in [
        ("/tokens/0/sha256", json!("1234")),
        ("/tokens/0/id", json!(" ")),
        ("/tokens/0/scopes", json!(["search:other"])),
    ] {
        let mut config = content.clone();
        *config.pointer_mut(pointer).unwrap() = bad;
        write_config(&fixture.config, &config);
        assert!(fixture.server().with_search(&fixture.config).is_err());
    }
    let mut config = content.clone();
    config["unknown"] = json!(true);
    write_config(&fixture.config, &config);
    assert!(fixture.server().with_search(&fixture.config).is_err());
    write_config(&fixture.config, &content);

    let link = fixture.root.join("link.json");
    std::os::unix::fs::symlink(&fixture.config, &link).unwrap();
    assert!(fixture.server().with_search(&link).is_err());
    fs::set_permissions(&fixture.config, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(fixture.server().with_search(&fixture.config).is_err());
}

#[test]
fn viewer_credentials_cannot_reach_search_or_fall_through() {
    let fixture = Fixture::new(None);
    let server = fixture.server();
    let addr = server.local_addr().unwrap();
    let (token, _) = read_token::create(&fixture.received, simple_pair::now().unwrap()).unwrap();
    let sessions = semon_sessions::Options::default();
    let server = server
        .with_viewer(semon_sessions::Viewer::received(
            semon_sessions::ServeOptions {
                sessions: sessions.clone(),
                machines: vec![],
                received: Some(semon_sessions::ReceivedMachines::new(
                    fixture.received.clone(),
                    &sessions,
                )),
                listen: addr.to_string(),
            },
            addr.port(),
            Vec::new(),
            Arc::new(read_token::Access(fixture.received.clone())),
        ))
        .unwrap();
    let addr = start(server.with_search(&fixture.config).unwrap());
    let login = request(addr, "GET", &format!("/?t={}", token.expose()), "", "");
    assert_eq!(login.status, 303);
    let cookie = login
        .headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("set-cookie")
                .then(|| value.trim().split(';').next().unwrap())
        })
        .unwrap();
    for auth in [
        String::new(),
        "Authorization: Bearer fixture-incorrect\r\n".into(),
        format!("Authorization: Bearer {}\r\n", token.expose()),
        format!("Cookie: {cookie}\r\n"),
    ] {
        for (method, path) in [("GET", "/api/search?q=fixture"), ("POST", "/mcp")] {
            let reply = request(addr, method, path, &auth, "");
            assert_eq!(reply.status, 401);
            assert_eq!(reply.json(), json!({"error": "request refused"}));
        }
    }
    assert!(!fixture.db.exists());
    let disabled_fixture = Fixture::new(None);
    let disabled = start(disabled_fixture.server());
    assert_eq!(get(disabled, "q=fixture", FLEET).status, 404);
}

#[test]
fn http_and_mcp_validate_their_framing_and_shared_arguments() {
    let fixture = Fixture::new(Some("full"));
    let mut db = schema::open(&fixture.db).unwrap();
    schema::apply_batch(
        &mut db,
        &source("fixture-source", "fixture-host", Corpus::Fleet, 800),
        &[document(
            "fixture-path",
            "user",
            "fixtures for the search endpoint",
            20,
        )],
        &[],
    )
    .unwrap();
    let addr = fixture.start();
    for query in [
        "q=",
        "q=%21%21",
        "q=fixture&q=fixture",
        "q=%zz",
        "q=fixture&unknown=1",
        "status=1&q=fixture",
        "status=1&limit=2",
        "status=true",
        "q=fixture&kind=unknown",
        "q=fixture&thread=",
        "q=fixture&since=bad",
        "q=fixture&limit=51",
    ] {
        assert_eq!(get(addr, query, FLEET).status, 400, "{query}");
    }
    assert_eq!(
        get(addr, &format!("q={}", "文".repeat(513)), FLEET).status,
        400
    );
    assert_eq!(
        get(addr, &format!("q={}", "x".repeat(4096)), FLEET).status,
        414
    );
    let auth = format!("Authorization: Bearer {FLEET}\r\n");
    for (method, route, headers, status) in [
        ("POST", "/api/search?q=fixture", String::new(), 405),
        (
            "GET",
            "/api/search?q=fixture",
            "Content-Length: 1\r\n".into(),
            400,
        ),
        (
            "GET",
            "/api/search?q=fixture",
            format!("X-Fixture: {}\r\n", "x".repeat(8192)),
            431,
        ),
        ("DELETE", "/mcp", String::new(), 405),
    ] {
        assert_eq!(
            request(addr, method, route, &format!("{auth}{headers}"), "").status,
            status
        );
    }

    let initialized = rpc(
        addr,
        OWNER,
        "initialize",
        json!({"protocolVersion": "2025-06-18"}),
    );
    assert_eq!(initialized["result"]["serverInfo"]["name"], "semon-search");
    assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(initialized["result"]["capabilities"], json!({"tools": {}}));
    assert_eq!(rpc(addr, OWNER, "ping", json!({}))["result"], json!({}));
    let list = rpc(addr, OWNER, "tools/list", json!({}));
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "search");
    assert_eq!(tools[0]["inputSchema"]["additionalProperties"], false);
    assert_eq!(
        tools[0]["inputSchema"]["properties"]["limit"]["maximum"],
        50
    );
    let query = rpc(
        addr,
        OWNER,
        "tools/call",
        json!({
            "name": "search", "arguments": {"query": "fixture", "host": "fixture-host"}
        }),
    );
    assert_eq!(query["result"]["structuredContent"]["total"], 1);
    assert_eq!(
        query["result"]["structuredContent"]["hits"][0]["path_or_link"],
        "fixture-path"
    );
    let missing = rpc(
        addr,
        OWNER,
        "tools/call",
        json!({
            "name": "search", "arguments": {"query": "nomatchingterm"}
        }),
    );
    assert_eq!(missing["result"]["structuredContent"]["total"], 0);
    let status = rpc(
        addr,
        OWNER,
        "tools/call",
        json!({
            "name": "search", "arguments": {"status": true}
        }),
    );
    assert_eq!(status["result"]["structuredContent"]["zero_results"], 1);
    assert_eq!(
        status["result"]["structuredContent"]["hosts"]["fixture-host"]["lag_secs"],
        1
    );
    for (method, params) in [
        ("resources/list", json!({})),
        ("tools/call", json!({"name": "view", "arguments": {}})),
    ] {
        assert_eq!(rpc(addr, OWNER, method, params)["error"]["code"], -32601);
    }
    for arguments in [
        json!({"status": true, "query": "fixture"}),
        json!({"query": "文".repeat(513)}),
        json!({"query": "fixture", "kind": null}),
    ] {
        let bad = rpc(
            addr,
            OWNER,
            "tools/call",
            json!({"name": "search", "arguments": arguments}),
        );
        assert_eq!(bad["error"]["code"], -32602);
    }
    let batch = post(
        addr,
        "/mcp",
        OWNER,
        &json!([{"jsonrpc": "2.0", "id": 1, "method": "ping"}]),
    );
    assert_eq!(batch.json()["error"]["code"], -32600);
    let auth = format!("Authorization: Bearer {OWNER}\r\n");
    for (path, headers, status) in [
        ("/mcp".into(), String::new(), 411),
        ("/mcp".into(), "Transfer-Encoding: chunked\r\n".into(), 411),
        (
            "/mcp".into(),
            "Content-Length: 65537\r\nExpect: 100-continue\r\n".into(),
            413,
        ),
        (
            format!("/mcp?{}", "x".repeat(4096)),
            "Content-Length: 0\r\n".into(),
            414,
        ),
        (
            "/mcp".into(),
            format!("X-Fixture: {}\r\nContent-Length: 0\r\n", "x".repeat(8192)),
            431,
        ),
    ] {
        assert_eq!(
            request(addr, "POST", &path, &format!("{auth}{headers}"), "").status,
            status
        );
    }
}

#[test]
fn rate_limits_one_token_across_routes_and_spares_other_tokens() {
    let fixture = Fixture::new(None);
    let addr = fixture.start();
    assert_eq!(rpc(addr, FLEET, "ping", json!({}))["result"], json!({}));
    let refused = (0..40)
        .find_map(|_| {
            let reply = get(addr, "status=1", FLEET);
            (reply.status == 429).then_some(reply)
        })
        .expect("burst exceeded");
    assert!(refused.headers.contains("Retry-After: 1"));
    assert_eq!(rpc(addr, OWNER, "ping", json!({}))["result"], json!({}));
}

#[test]
fn eight_searches_leave_push_admission_available_during_indexing() {
    let fixture = Fixture::new(None);
    let mut db = schema::open(&fixture.db).unwrap();
    let server = fixture.server().with_search(&fixture.config).unwrap();
    let code = simple_pair::issue(&fixture.received, simple_pair::now().unwrap())
        .unwrap()
        .0;
    let addr = start(server);
    let paired = post(
        addr,
        "/v1/pair",
        "",
        &json!({
            "version": 1,
            "code": display_code(&code).expose(),
            "machine_id": "machine-1000000000000001",
            "hostname": "fixture-push-host",
        }),
    )
    .json();
    let token = paired["token"].as_str().unwrap();

    let pending = (0..8).map(|_| {
        let mut socket = connect(addr);
        write!(socket, "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {FLEET}\r\nContent-Length: 41\r\nExpect: 100-continue\r\n\r\n").unwrap();
        let mut interim = [0; 25];
        socket.read_exact(&mut interim).unwrap();
        assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
        socket
    }).collect::<Vec<_>>();
    let busy = get(addr, "status=1", OWNER);
    assert_eq!(busy.status, 503);
    assert!(busy.headers.contains("Retry-After: 1"));

    let home = fixture.root.join("local");
    let path = home.join("projects/fixture/thread-a.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let input = json!({
        "type": "user", "sessionId": "thread-fixture", "uuid": "fixture-event",
        "message": {"role": "user", "content": "simultaneous indexing"}
    })
    .to_string()
        + "\n";
    fs::write(path, &input).unwrap();
    let (entered, indexing) = mpsc::sync_channel(0);
    let (release, resume) = mpsc::channel();
    let indexer = thread::spawn(move || {
        let mut active = false;
        index_pass(
            &mut db,
            &IndexOptions {
                local_claude_dirs: vec![home],
                batch_max_bytes: 16,
                ..IndexOptions::default()
            },
            |delay| {
                if !active && !delay.is_zero() {
                    active = true;
                    entered.send(()).unwrap();
                    resume.recv_timeout(TIMEOUT).unwrap();
                }
                Ok(())
            },
        )
        .unwrap()
    });
    indexing.recv_timeout(TIMEOUT).unwrap();
    let append = Append {
        root: "claude".into(),
        path: "projects/fixture/pushed.jsonl".into(),
        redactor_version: semon_push::redact::VERSION,
        offset: 0,
        generation: None,
        relocation: None,
        head_sha256: head_sha256(input.as_bytes()),
        bytes: base64_encode(input.as_bytes()),
        replace: false,
    };
    assert_eq!(
        post(addr, "/v1/push/append", token, &json!(append)).status,
        200
    );
    release.send(()).unwrap();
    let report = indexer.join().unwrap();
    assert_eq!(report.indexed, 1);
    assert_eq!(report.unavailable, 0);

    // Finish a live request on the original authenticated connection.
    let mut pending = pending;
    let mut socket = pending.pop().unwrap();
    let ping = br#"{"jsonrpc":"2.0","method":"ping","id":1}"#;
    assert_eq!(ping.len(), 40);
    socket.write_all(ping).unwrap();
    socket.write_all(b" ").unwrap();
    assert_eq!(response(socket).json()["result"], json!({}));
    drop(pending);
    assert_eq!(get(addr, "status=1", OWNER).status, 200);
}
