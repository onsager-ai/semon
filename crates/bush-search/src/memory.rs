//! Fail-closed indexing of receiver-owned and explicitly selected Claude Markdown memory.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::{
    Result,
    schema::{self, Corpus, Cursor, Document},
    source::{epoch_ms, hash_field, identity},
    text::redact_metadata,
};

const MAX_FILE: u64 = 4 * 1024 * 1024;
const MAX_MANIFEST: u64 = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct MemoryOptions {
    pub policy_path: Option<PathBuf>,
    pub received_dir: Option<PathBuf>,
    pub allowed_received_machines: Vec<String>,
    pub exclude_machines: Vec<String>,
    pub local_claude_dirs: Vec<PathBuf>,
    pub local_host: String,
    pub local_origin: Option<String>,
    pub allowed_projects: Vec<String>,
}

impl Default for MemoryOptions {
    fn default() -> Self {
        Self {
            policy_path: None,
            received_dir: None,
            allowed_received_machines: Vec::new(),
            exclude_machines: Vec::new(),
            local_claude_dirs: Vec::new(),
            local_host: "localhost".into(),
            local_origin: None,
            allowed_projects: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize, serde::Serialize, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
struct PolicyRule {
    origin_kind: String,
    origin: String,
    harness: String,
    project: String,
    #[serde(default)]
    file: Option<String>,
    scope: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyFile {
    version: u32,
    default_scope: String,
    rules: Vec<PolicyRule>,
}

#[derive(Debug, Clone)]
pub struct MemoryPolicy {
    rules: Vec<PolicyRule>,
}

impl MemoryPolicy {
    pub fn load(path: &Path) -> io::Result<Self> {
        let policy: PolicyFile = semon_sessions::owner_log::read_private_json(path)?;
        if policy.version != 1 || policy.default_scope != "deny" {
            return Err(invalid(
                "unsupported memory policy version or default scope",
            ));
        }
        let mut seen = BTreeSet::new();
        for rule in &policy.rules {
            if !matches!(rule.origin_kind.as_str(), "received" | "local")
                || (rule.origin_kind == "received"
                    && !semon_sessions::is_machine_name(&rule.origin))
                || (rule.origin_kind == "local"
                    && (rule.origin.is_empty()
                        || rule.origin.trim() != rule.origin
                        || rule
                            .origin
                            .chars()
                            .any(|c| c.is_control() || c == '/' || c == '\\')))
                || rule.harness != "claude"
                || !valid_project_slug(&rule.project)
                || !matches!(rule.scope.as_str(), "fleet" | "owner_log" | "deny")
                || rule
                    .file
                    .as_ref()
                    .is_some_and(|f| !valid_path(&format!("claude/{}/{f}", rule.project)))
                || !seen.insert((
                    rule.origin_kind.clone(),
                    rule.origin.clone(),
                    rule.harness.clone(),
                    rule.project.clone(),
                    rule.file.clone(),
                ))
            {
                return Err(invalid("invalid or duplicate memory policy rule"));
            }
        }
        Ok(Self {
            rules: policy.rules,
        })
    }

    fn projects(&self, kind: &str, origin: &str) -> BTreeSet<String> {
        self.rules
            .iter()
            .filter(|r| r.origin_kind == kind && r.origin == origin)
            .map(|r| r.project.clone())
            .collect()
    }

    fn effective_scopes(&self, kind: &str, origin: &str) -> BTreeSet<Corpus> {
        let mut scopes = BTreeSet::new();
        for project in self.projects(kind, origin) {
            let rules: Vec<_> = self
                .rules
                .iter()
                .filter(|r| r.origin_kind == kind && r.origin == origin && r.project == project)
                .collect();
            let project_scope = rules
                .iter()
                .find(|r| r.file.is_none())
                .map(|r| r.scope.as_str());
            if project_scope == Some("deny") {
                continue;
            }
            if project_scope == Some("owner_log") {
                scopes.insert(Corpus::OwnerLog);
            }
            if project_scope == Some("fleet") {
                scopes.insert(Corpus::Fleet);
            }
            for rule in rules.into_iter().filter(|r| r.file.is_some()) {
                match rule.scope.as_str() {
                    "owner_log" => {
                        scopes.insert(Corpus::OwnerLog);
                    }
                    "fleet" if project_scope != Some("owner_log") => {
                        scopes.insert(Corpus::Fleet);
                    }
                    _ => {}
                }
            }
        }
        scopes
    }

    fn effective_projects(&self, kind: &str, origin: &str) -> BTreeSet<String> {
        self.projects(kind, origin)
            .into_iter()
            .filter(|project| {
                let rules: Vec<_> = self
                    .rules
                    .iter()
                    .filter(|r| {
                        r.origin_kind == kind && r.origin == origin && r.project == *project
                    })
                    .collect();
                let project_scope = rules
                    .iter()
                    .find(|r| r.file.is_none())
                    .map(|r| r.scope.as_str());
                project_scope != Some("deny")
                    && (matches!(project_scope, Some("fleet" | "owner_log"))
                        || rules.iter().any(|r| r.file.is_some() && r.scope != "deny"))
            })
            .collect()
    }

    fn digest(&self, kind: &str, origin: &str) -> String {
        let mut relevant: Vec<_> = self
            .rules
            .iter()
            .filter(|r| r.origin_kind == kind && r.origin == origin)
            .cloned()
            .collect();
        relevant.sort();
        hex::encode(Sha256::digest(
            serde_json::to_vec(&relevant).expect("serializable policy rules"),
        ))
    }

    fn classify(&self, kind: &str, origin: &str, path: &str) -> Option<Corpus> {
        let mut parts = path.split('/');
        let (Some("claude"), Some(project), Some(file), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        let matches: Vec<_> = self
            .rules
            .iter()
            .filter(|r| {
                r.origin_kind == kind
                    && r.origin == origin
                    && r.harness == "claude"
                    && r.project == project
                    && r.file.as_deref().is_none_or(|f| f == file)
            })
            .collect();
        if matches.is_empty() || matches.iter().any(|r| r.scope == "deny") {
            return None;
        }
        if matches.iter().any(|r| r.scope == "owner_log") {
            Some(Corpus::OwnerLog)
        } else {
            Some(Corpus::Fleet)
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct MemoryReport {
    pub indexed: usize,
    pub unavailable: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    version: u32,
    generated_at: String,
    redactor_version: u32,
    entries: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    path: String,
    sha256: String,
    bytes: u64,
    mtime_ms: i64,
}

struct FileDoc {
    path: String,
    body: String,
    digest: String,
    bytes: u64,
    mtime_ms: i64,
}

/// Reconcile the explicitly selected memory sources. Empty allowlists never admit data.
pub fn index_memory(conn: &mut Connection, options: &MemoryOptions) -> Result<MemoryReport> {
    if let Some(path) = &options.policy_path {
        let policy = match MemoryPolicy::load(path) {
            Ok(policy) => policy,
            Err(_) => {
                policy_unavailable(conn)?;
                return Ok(MemoryReport {
                    indexed: 0,
                    unavailable: 1,
                });
            }
        };
        return index_with_policy(conn, options, &policy);
    }
    let projects: BTreeSet<_> = options
        .allowed_projects
        .iter()
        .filter(|project| valid_project_slug(project))
        .cloned()
        .collect();
    let excluded: BTreeSet<_> = options.exclude_machines.iter().cloned().collect();
    let mut report = MemoryReport::default();
    let mut active = BTreeSet::new();

    if !projects.is_empty() {
        if let Some(root) = &options.received_dir {
            for machine in &options.allowed_received_machines {
                if !semon_sessions::is_machine_name(machine) || excluded.contains(machine) {
                    continue;
                }
                let source_id = identity(&["memory", "received", machine]);
                if !active.insert(source_id.clone()) {
                    continue;
                }
                let machine_dir = root.join("machines").join(machine);
                let host = received_hostname(&machine_dir).unwrap_or_else(|| machine.clone());
                let snapshot = received_snapshot(&machine_dir.join("memory"), &projects);
                match snapshot {
                    Ok((docs, revision)) => {
                        report.indexed += docs.len();
                        reconcile(
                            conn, &source_id, &host, machine, "received", &revision, docs,
                        )?;
                    }
                    Err(_) => {
                        unavailable(conn, &source_id, &host)?;
                        report.unavailable += 1;
                    }
                }
            }
        }
        if !options.local_claude_dirs.is_empty() {
            let local = options
                .local_origin
                .as_deref()
                .unwrap_or(&options.local_host);
            let homes: BTreeSet<_> = options.local_claude_dirs.iter().collect();
            let multi_home = homes.len() > 1;
            for home in homes {
                let home_name = hex::encode(Sha256::digest(home.as_os_str().as_encoded_bytes()));
                let source_id = if !multi_home {
                    identity(&["memory", "local", local])
                } else {
                    identity(&["memory", "local", local, &home_name])
                };
                if !active.insert(source_id.clone()) {
                    continue;
                }
                let origin_id = if multi_home { &source_id } else { local };
                match local_snapshot(home, &projects) {
                    Ok(docs) => {
                        let revision = snapshot_revision(&docs, &projects);
                        report.indexed += docs.len();
                        reconcile(
                            conn,
                            &source_id,
                            &options.local_host,
                            origin_id,
                            "local",
                            &revision,
                            docs,
                        )?;
                    }
                    Err(_) => {
                        unavailable(conn, &source_id, &options.local_host)?;
                        report.unavailable += 1;
                    }
                }
            }
        }
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for id in &active {
        schema::delete_source(&tx, id, Corpus::OwnerLog)?;
        tx.execute(
            "DELETE FROM source_cursors WHERE source_id=?1 AND scope='owner_log' AND source_kind='memory'",
            [id],
        )?;
    }
    cleanup_stale(&tx, &active)?;
    tx.commit()?;
    Ok(report)
}

fn index_with_policy(
    conn: &mut Connection,
    options: &MemoryOptions,
    policy: &MemoryPolicy,
) -> Result<MemoryReport> {
    let excluded: BTreeSet<_> = options.exclude_machines.iter().cloned().collect();
    let mut active = BTreeSet::new();
    let mut report = MemoryReport::default();
    for machine in policy
        .rules
        .iter()
        .filter(|r| r.origin_kind == "received")
        .map(|r| r.origin.clone())
        .collect::<BTreeSet<_>>()
    {
        if excluded.contains(&machine) || !semon_sessions::is_machine_name(&machine) {
            continue;
        }
        let id = identity(&["memory", "received", &machine]);
        let scopes = policy.effective_scopes("received", &machine);
        if scopes.is_empty() {
            continue;
        }
        active.insert(id.clone());
        let machine_dir = options
            .received_dir
            .as_ref()
            .map(|root| root.join("machines").join(&machine));
        let host = machine_dir
            .as_deref()
            .and_then(received_hostname)
            .unwrap_or_else(|| machine.clone());
        let projects = policy.effective_projects("received", &machine);
        let pd = policy.digest("received", &machine);
        let snapshot = machine_dir
            .as_ref()
            .ok_or_else(|| invalid("received memory root is not configured"))
            .and_then(|dir| received_snapshot(&dir.join("memory"), &projects));
        match snapshot {
            Ok((docs, revision)) => {
                report.indexed += docs
                    .values()
                    .filter(|doc| policy.classify("received", &machine, &doc.path).is_some())
                    .count();
                let revision = format!("{revision}:{pd}");
                reconcile_policy(
                    conn,
                    PolicySource {
                        id: &id,
                        host: &host,
                        origin: &machine,
                        origin_key: &machine,
                        kind: "received",
                    },
                    &revision,
                    docs,
                    policy,
                )?;
            }
            Err(_) => {
                mark_configured_unavailable(conn, &id, &host, policy, "received", &machine)?;
                report.unavailable += 1;
            }
        }
    }
    let local = options
        .local_origin
        .as_deref()
        .unwrap_or(&options.local_host);
    let local_projects = policy.effective_projects("local", local);
    let local_scopes = policy.effective_scopes("local", local);
    if !local_scopes.is_empty() {
        let homes: BTreeSet<_> = options.local_claude_dirs.iter().collect();
        if homes.is_empty() {
            let id = identity(&["memory", "local", local]);
            active.insert(id.clone());
            mark_configured_unavailable(conn, &id, &options.local_host, policy, "local", local)?;
            report.unavailable += 1;
        }
        let multi_home = homes.len() > 1;
        for home in homes {
            let home_name = hex::encode(Sha256::digest(home.as_os_str().as_encoded_bytes()));
            let id = if multi_home {
                identity(&["memory", "local", local, &home_name])
            } else {
                identity(&["memory", "local", local])
            };
            active.insert(id.clone());
            let pd = policy.digest("local", local);
            let origin_key = if multi_home { id.as_str() } else { local };
            match local_snapshot(home, &local_projects) {
                Ok(docs) => {
                    report.indexed += docs
                        .values()
                        .filter(|doc| policy.classify("local", local, &doc.path).is_some())
                        .count();
                    let revision = format!("{}:{pd}", snapshot_revision(&docs, &local_projects));
                    reconcile_policy(
                        conn,
                        PolicySource {
                            id: &id,
                            host: &options.local_host,
                            origin: local,
                            origin_key,
                            kind: "local",
                        },
                        &revision,
                        docs,
                        policy,
                    )?;
                }
                Err(_) => {
                    mark_configured_unavailable(
                        conn,
                        &id,
                        &options.local_host,
                        policy,
                        "local",
                        local,
                    )?;
                    report.unavailable += 1;
                }
            }
        }
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    cleanup_stale(&tx, &active)?;
    tx.execute(
        "DELETE FROM source_cursors WHERE source_id='memory:policy' AND scope='owner_log'",
        [],
    )?;
    tx.commit()?;
    Ok(report)
}

fn mark_configured_unavailable(
    conn: &mut Connection,
    id: &str,
    host: &str,
    policy: &MemoryPolicy,
    kind: &str,
    origin: &str,
) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let scopes = policy.effective_scopes(kind, origin);
    for corpus in [Corpus::Fleet, Corpus::OwnerLog] {
        if scopes.contains(&corpus) {
            set_unavailable(&tx, id, host, corpus.as_str())?;
        } else {
            schema::delete_source(&tx, id, corpus)?;
            tx.execute("DELETE FROM source_cursors WHERE source_id=?1 AND scope=?2 AND source_kind='memory'", params![id, corpus.as_str()])?;
        }
    }
    tx.commit()
}

fn set_unavailable(conn: &Connection, id: &str, host: &str, scope: &str) -> rusqlite::Result<()> {
    let corpus = if scope == "owner_log" {
        "owner_log"
    } else {
        "fleet"
    };
    conn.execute("INSERT INTO source_cursors (source_id,host,source_kind,scope,state,received_cursor,received_at_ms) VALUES (?1,?2,'memory',?3,'unavailable',NULL,NULL) ON CONFLICT(source_id,scope) DO UPDATE SET state='unavailable',host=excluded.host,received_cursor=NULL,received_at_ms=NULL", params![id, redact_metadata(host), corpus])?;
    Ok(())
}

fn policy_unavailable(conn: &mut Connection) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let ids = {
        let mut stmt =
            tx.prepare("SELECT DISTINCT source_id FROM source_cursors WHERE source_kind='memory'")?;
        stmt.query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in ids {
        tx.execute("UPDATE source_cursors SET state='unavailable',received_cursor=NULL,received_at_ms=NULL WHERE source_id=?1 AND source_kind='memory'", [&id])?;
    }
    tx.execute("INSERT INTO source_cursors (source_id,host,source_kind,scope,state) SELECT 'memory:policy','memory-policy','memory','owner_log','unavailable' WHERE NOT EXISTS (SELECT 1 FROM source_cursors WHERE source_kind='memory' AND scope='owner_log') ON CONFLICT(source_id,scope) DO UPDATE SET state='unavailable',received_cursor=NULL,received_at_ms=NULL", [])?;
    tx.commit()
}

fn cleanup_stale(
    tx: &rusqlite::Transaction<'_>,
    active: &BTreeSet<String>,
) -> rusqlite::Result<()> {
    let ids = {
        let mut stmt = tx.prepare("SELECT DISTINCT source_id FROM source_cursors WHERE source_kind='memory' AND scope IN ('fleet','owner_log') UNION SELECT DISTINCT source_id FROM documents WHERE kind='memory' AND scope IN ('fleet','owner_log')")?;
        stmt.query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in ids {
        if !active.contains(&id) {
            schema::delete_source(tx, &id, Corpus::Fleet)?;
            schema::delete_source(tx, &id, Corpus::OwnerLog)?;
            tx.execute(
                "DELETE FROM source_cursors WHERE source_id=?1 AND source_kind='memory'",
                [&id],
            )?;
        }
    }
    Ok(())
}

struct PolicySource<'a> {
    id: &'a str,
    host: &'a str,
    origin: &'a str,
    origin_key: &'a str,
    kind: &'a str,
}

fn reconcile_policy(
    conn: &mut Connection,
    source: PolicySource<'_>,
    revision: &str,
    docs: BTreeMap<String, FileDoc>,
    policy: &MemoryPolicy,
) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = epoch_ms(SystemTime::now());
    let scopes = policy.effective_scopes(source.kind, source.origin);
    let expected_host = redact_metadata(source.host);
    let cursors = {
        let mut stmt = tx.prepare("SELECT scope,host,state,received_cursor,indexed_cursor FROM source_cursors WHERE source_id=?1 AND source_kind='memory'")?;
        stmt.query_map([source.id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let unchanged = cursors.len() == scopes.len()
        && cursors
            .iter()
            .all(|(scope, host, state, received, indexed)| {
                let corpus = match scope.as_str() {
                    "fleet" => Corpus::Fleet,
                    "owner_log" => Corpus::OwnerLog,
                    _ => return false,
                };
                scopes.contains(&corpus)
                    && host == &expected_host
                    && state == "ready"
                    && received.as_deref() == Some(revision)
                    && indexed.as_deref() == Some(revision)
            });
    if unchanged {
        tx.commit()?;
        return Ok(());
    }
    let mut fleet = Vec::new();
    let mut owner = Vec::new();
    let mut keys = BTreeSet::new();
    for doc in docs.values() {
        if let Some(scope) = policy.classify(source.kind, source.origin, &doc.path) {
            let key = identity(&[
                "memory",
                source.kind,
                source.origin_key,
                "claude",
                &doc.path,
            ]);
            keys.insert(key.clone());
            if scope == Corpus::Fleet {
                fleet.push((key, doc));
            } else {
                owner.push((key, doc));
            }
        }
    }
    let existing = {
        let mut stmt = tx
            .prepare("SELECT source_key FROM documents WHERE source_id=?1 AND scope IN ('fleet','owner_log')")?;
        stmt.query_map([source.id], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for key in existing {
        if !keys.contains(&key) {
            schema::delete(&tx, &key)?;
        }
    }
    for (corpus, entries) in [(Corpus::Fleet, &fleet), (Corpus::OwnerLog, &owner)] {
        let cursor = Cursor {
            source_id: source.id,
            host: source.host,
            source_kind: "memory",
            corpus,
            received_cursor: Some(revision),
            received_at_ms: now,
            indexed_cursor: Some(revision),
            indexed_at_ms: now,
            state: "ready",
        };
        for (key, doc) in entries {
            schema::upsert(
                &tx,
                &cursor,
                &Document {
                    source_key: key,
                    kind: "memory",
                    thread: None,
                    repo: None,
                    path_or_link: &doc.path,
                    authored_at_ms: Some(doc.mtime_ms),
                    text: &doc.body,
                },
            )?;
        }
        let configured = scopes.contains(&corpus);
        if configured {
            schema::write_cursor(&tx, &cursor)?;
        } else {
            tx.execute(
                "DELETE FROM source_cursors WHERE source_id=?1 AND scope=?2 AND source_kind='memory'",
                params![source.id, corpus.as_str()],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

pub fn valid_project_slug(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('.')
        && !s.chars().any(|c| c.is_control() || c == '/' || c == '\\')
}

fn valid_path(path: &str) -> bool {
    if path.len() > 1024
        || path.starts_with('/')
        || path.chars().any(|c| c == '\\' || c.is_control())
    {
        return false;
    }
    let parts: Vec<_> = path.split('/').collect();
    if parts.len() != 3
        || parts[0] != "claude"
        || parts.iter().any(|p| {
            p.is_empty()
                || *p == "."
                || *p == ".."
                || p.starts_with('.')
                || p.ends_with(".seal")
                || p.ends_with(".key")
        })
    {
        return false;
    }
    valid_project_slug(parts[1])
        && parts[2]
            .strip_suffix(".md")
            .is_some_and(|stem| !stem.is_empty() && !stem.starts_with('.'))
}

fn received_snapshot(
    dir: &Path,
    projects: &BTreeSet<String>,
) -> io::Result<(BTreeMap<String, FileDoc>, String)> {
    let manifest_path = dir.join("manifest.json");
    let bytes = read_secure(&manifest_path, MAX_MANIFEST)?;
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(invalid)?;
    if manifest.version != 1
        || manifest.redactor_version != 1
        || manifest.generated_at.trim().is_empty()
        || chrono::DateTime::parse_from_rfc3339(&manifest.generated_at).is_err()
    {
        return Err(invalid("invalid manifest metadata"));
    }
    let mut seen = BTreeSet::new();
    let mut docs = BTreeMap::new();
    for entry in manifest.entries {
        if !valid_path(&entry.path)
            || !seen.insert(entry.path.clone())
            || !valid_sha(&entry.sha256)
            || entry.bytes > MAX_FILE
            || entry.mtime_ms < 0
        {
            return Err(invalid("invalid manifest entry"));
        }
        let project = entry.path.split('/').nth(1).unwrap_or_default();
        if !projects.contains(project) {
            continue;
        }
        let file = read_secure(&dir.join(&entry.path), MAX_FILE)?;
        if file.len() as u64 != entry.bytes || hex::encode(Sha256::digest(&file)) != entry.sha256 {
            return Err(invalid("memory file digest mismatch"));
        }
        let body = String::from_utf8(file).map_err(invalid)?;
        docs.insert(
            entry.path.clone(),
            FileDoc {
                path: entry.path,
                body,
                digest: entry.sha256,
                bytes: entry.bytes,
                mtime_ms: entry.mtime_ms,
            },
        );
    }
    let mut hash = Sha256::new();
    hash_field(&mut hash, &bytes);
    hash_field(&mut hash, &manifest.redactor_version.to_be_bytes());
    hash_field(&mut hash, &project_digest(projects));
    Ok((docs, hex::encode(hash.finalize())))
}

fn local_snapshot(
    home: &Path,
    projects: &BTreeSet<String>,
) -> io::Result<BTreeMap<String, FileDoc>> {
    let home = local_scan_path(home);
    safe_local_directory(&home)?;
    let mut docs = BTreeMap::new();
    for project in projects {
        if !valid_project_slug(project) {
            continue;
        }
        let directory = home.join("projects").join(project).join("memory");
        let projects_dir = home.join("projects");
        safe_existing_components(&projects_dir)?;
        match fs::symlink_metadata(&projects_dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
            Ok(md) if md.is_dir() => {}
            Ok(_) => return Err(invalid("projects is not a directory")),
        }
        let project_dir = projects_dir.join(project);
        safe_existing_components(&project_dir)?;
        match fs::symlink_metadata(&project_dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
            Ok(md) if md.is_dir() => {}
            Ok(_) => return Err(invalid("project is not a directory")),
        }
        safe_existing_components(&directory)?;
        match fs::symlink_metadata(&directory) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
            Ok(md) if md.is_dir() => {}
            Ok(_) => return Err(invalid("memory directory is not a directory")),
        }
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if name.starts_with('.') || !name.ends_with(".md") {
                continue;
            }
            let path = entry.path();
            let md = fs::symlink_metadata(&path)?;
            if !md.is_file() {
                continue;
            }
            let bytes = read_secure(&path, MAX_FILE)?;
            let mtime_ms = md.modified().ok().and_then(epoch_ms).unwrap_or(0);
            let rel = format!("claude/{project}/{name}");
            if !valid_path(&rel) {
                continue;
            }
            let digest = hex::encode(Sha256::digest(&bytes));
            let len = bytes.len() as u64;
            let body = String::from_utf8(bytes).map_err(invalid)?;
            docs.insert(
                rel.clone(),
                FileDoc {
                    path: rel,
                    body,
                    digest,
                    bytes: len,
                    mtime_ms,
                },
            );
        }
    }
    Ok(docs)
}

fn snapshot_revision(docs: &BTreeMap<String, FileDoc>, projects: &BTreeSet<String>) -> String {
    let mut hash = Sha256::new();
    for doc in docs.values() {
        hash_field(&mut hash, doc.path.as_bytes());
        hash_field(&mut hash, doc.digest.as_bytes());
        hash_field(&mut hash, &doc.bytes.to_be_bytes());
        hash_field(&mut hash, &doc.mtime_ms.to_be_bytes());
    }
    hash_field(&mut hash, &project_digest(projects));
    hex::encode(hash.finalize())
}

fn project_digest(projects: &BTreeSet<String>) -> Vec<u8> {
    let mut h = Sha256::new();
    for p in projects {
        hash_field(&mut h, p.as_bytes());
    }
    h.finalize().to_vec()
}
fn valid_sha(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn invalid(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

fn read_secure(path: &Path, cap: u64) -> io::Result<Vec<u8>> {
    for component in path.components() {
        if matches!(component, Component::ParentDir) {
            return Err(invalid("parent component"));
        }
    }
    let file = semon_sessions::open_read_only_input(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() || opened.len() > cap {
        return Err(invalid("memory file exceeds limit"));
    }
    let mut bytes = Vec::with_capacity(opened.len() as usize);
    file.take(cap + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(invalid("memory file exceeds limit"));
    }
    Ok(bytes)
}

fn safe_local_directory(home: &Path) -> io::Result<()> {
    let path = local_scan_path(home);
    safe_existing_components(&path)?;
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(()),
        Ok(_) => Err(invalid("Claude home is not a real directory")),
        Err(error) => Err(error),
    }
}

fn local_scan_path(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        for (alias, canonical) in [("/tmp", "/private/tmp"), ("/var", "/private/var")] {
            if let Ok(tail) = home.strip_prefix(alias) {
                return Path::new(canonical).join(tail);
            }
        }
    }
    home.to_owned()
}

fn safe_existing_components(path: &Path) -> io::Result<()> {
    let mut current = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::Prefix(_) => current.push(component.as_os_str()),
            Component::CurDir => {}
            Component::Normal(part) => {
                current.push(part);
                match fs::symlink_metadata(&current) {
                    Ok(metadata) if metadata.file_type().is_symlink() => {
                        return Err(invalid("symlink in memory directory path"));
                    }
                    Ok(metadata) if !metadata.is_dir() => {
                        return Err(invalid("non-directory in memory directory path"));
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                    Err(error) => return Err(error),
                }
            }
            Component::ParentDir => return Err(invalid("parent component")),
        }
    }
    Ok(())
}

fn received_hostname(dir: &Path) -> Option<String> {
    #[derive(Deserialize)]
    struct Facts {
        hostname: String,
    }
    let bytes = read_secure(&dir.join("facts.json"), 16 * 1024 * 1024).ok()?;
    let facts: Facts = serde_json::from_slice(&bytes).ok()?;
    let name = facts.hostname.trim();
    ((1..=253).contains(&name.len())
        && !name
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '~'))
    .then(|| redact_metadata(name))
}

fn unavailable(conn: &Connection, id: &str, host: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO source_cursors (source_id, host, source_kind, scope, received_cursor, received_at_ms, indexed_cursor, indexed_at_ms, state)
         VALUES (?1,?2,'memory','fleet',NULL,NULL,NULL,NULL,'unavailable')
         ON CONFLICT(source_id, scope) DO UPDATE SET host=excluded.host, source_kind=excluded.source_kind,
           state='unavailable', received_cursor=NULL, received_at_ms=NULL",
        params![id, redact_metadata(host)],
    )?;
    Ok(())
}

fn reconcile(
    conn: &mut Connection,
    id: &str,
    host: &str,
    origin_id: &str,
    origin_tag: &str,
    revision: &str,
    docs: BTreeMap<String, FileDoc>,
) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current = tx
        .query_row(
            "SELECT 1 FROM source_cursors WHERE source_id=?1 AND scope='fleet' AND state='ready' AND received_cursor=?2 AND indexed_cursor=?2 AND host=?3",
            params![id, revision, redact_metadata(host)],
            |_| Ok(()),
        )
        .optional()?;
    if current.is_some() {
        return Ok(());
    }
    let now = epoch_ms(SystemTime::now());
    let cursor = Cursor {
        source_id: id,
        host,
        source_kind: "memory",
        corpus: Corpus::Fleet,
        received_cursor: Some(revision),
        received_at_ms: now,
        indexed_cursor: Some(revision),
        indexed_at_ms: now,
        state: "ready",
    };
    let mut keys = BTreeSet::new();
    for doc in docs.values() {
        let key = identity(&["memory", origin_tag, origin_id, "claude", &doc.path]);
        keys.insert(key.clone());
        schema::upsert(
            &tx,
            &cursor,
            &Document {
                source_key: &key,
                kind: "memory",
                thread: None,
                repo: None,
                path_or_link: &doc.path,
                authored_at_ms: Some(doc.mtime_ms),
                text: &doc.body,
            },
        )?;
    }
    let stale = {
        let mut stmt =
            tx.prepare("SELECT source_key FROM documents WHERE source_id=?1 AND scope='fleet'")?;
        stmt.query_map([id], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for key in stale {
        if !keys.contains(&key) {
            schema::delete(&tx, &key)?;
        }
    }
    schema::write_cursor(&tx, &cursor)?;
    tx.commit()?;
    Ok(())
}
