//! Fail-closed indexing of receiver-owned and explicitly selected Claude Markdown memory.

use std::{
    collections::{BTreeMap, BTreeSet},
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

#[derive(Debug, Clone, Default)]
pub struct MemoryOptions {
    pub policy_path: Option<PathBuf>,
    pub received_dir: Option<PathBuf>,
    pub allowed_received_machines: Vec<String>,
    pub exclude_machines: Vec<String>,
    pub allowed_projects: Vec<String>,
}

#[derive(Debug, Deserialize, serde::Serialize, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
struct PolicyRule {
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
        let policy: PolicyFile = semon_sessions::owner_log::read_private_json_in_private_dir(path)?;
        if policy.version != 1 || policy.default_scope != "deny" {
            return Err(invalid(
                "unsupported memory policy version or default scope",
            ));
        }
        let mut seen = BTreeSet::new();
        for rule in &policy.rules {
            if !semon_sessions::is_machine_name(&rule.origin)
                || rule.harness != "claude"
                || !valid_project_slug(&rule.project)
                || !matches!(rule.scope.as_str(), "fleet" | "owner_log" | "deny")
                || rule
                    .file
                    .as_ref()
                    .is_some_and(|f| !valid_path(&format!("claude/{}/{f}", rule.project)))
                || !seen.insert((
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

    fn projects(&self, origin: &str) -> BTreeSet<String> {
        self.rules
            .iter()
            .filter(|r| r.origin == origin)
            .map(|r| r.project.clone())
            .collect()
    }

    fn effective_scopes(&self, origin: &str) -> BTreeSet<Corpus> {
        let mut scopes = BTreeSet::new();
        for project in self.projects(origin) {
            let rules: Vec<_> = self
                .rules
                .iter()
                .filter(|r| r.origin == origin && r.project == project)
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

    fn effective_projects(&self, origin: &str) -> BTreeSet<String> {
        self.projects(origin)
            .into_iter()
            .filter(|project| {
                let rules: Vec<_> = self
                    .rules
                    .iter()
                    .filter(|r| r.origin == origin && r.project == *project)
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

    fn classify(&self, origin: &str, path: &str) -> Option<Corpus> {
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
                r.origin == origin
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

    pub fn fleet_policy_digest(&self) -> String {
        self.global_digest(Corpus::Fleet)
    }

    pub fn owner_policy_digest(&self) -> String {
        self.global_digest(Corpus::OwnerLog)
    }

    pub fn origin_scope_digest(&self, origin: &str, scope: Corpus) -> String {
        let fleet_projects: BTreeSet<_> = self
            .projects(origin)
            .into_iter()
            .filter(|project| {
                let rules: Vec<_> = self
                    .rules
                    .iter()
                    .filter(|r| r.origin == origin && r.project == *project)
                    .collect();
                let project_scope = rules
                    .iter()
                    .find(|r| r.file.is_none())
                    .map(|r| r.scope.as_str());
                project_scope != Some("deny")
                    && (project_scope == Some("fleet")
                        || (project_scope != Some("owner_log")
                            && rules.iter().any(|r| r.file.is_some() && r.scope == "fleet")))
            })
            .collect();
        let mut rules: Vec<_> = self
            .rules
            .iter()
            .filter(|rule| {
                rule.origin == origin
                    && match scope {
                        Corpus::Fleet => fleet_projects.contains(&rule.project),
                        Corpus::OwnerLog => {
                            self.effective_scopes(origin).contains(&Corpus::OwnerLog)
                        }
                    }
            })
            .cloned()
            .collect();
        rules.sort();
        if scope == Corpus::Fleet {
            let projects = self.projects(origin);
            let mut projection = Vec::new();
            for project in &projects {
                let project_rules: Vec<_> =
                    rules.iter().filter(|r| r.project == *project).collect();
                let project_scope = project_rules
                    .iter()
                    .find(|r| r.file.is_none())
                    .map(|r| r.scope.as_str());
                match project_scope {
                    Some("fleet") => {
                        projection.push((origin, project.as_str(), "project", "fleet"));
                        for rule in project_rules
                            .into_iter()
                            .filter(|r| r.file.is_some() && r.scope != "fleet")
                        {
                            projection.push((
                                origin,
                                project.as_str(),
                                rule.file.as_deref().unwrap(),
                                "exclude",
                            ));
                        }
                    }
                    None => {
                        for rule in project_rules
                            .into_iter()
                            .filter(|r| r.file.is_some() && r.scope == "fleet")
                        {
                            projection.push((
                                origin,
                                project.as_str(),
                                rule.file.as_deref().unwrap(),
                                "fleet",
                            ));
                        }
                    }
                    _ => {}
                }
            }
            projection.sort();
            return hex::encode(Sha256::digest(
                serde_json::to_vec(&projection).expect("serializable policy projection"),
            ));
        }
        hex::encode(Sha256::digest(
            serde_json::to_vec(&rules).expect("serializable policy rules"),
        ))
    }

    fn global_digest(&self, scope: Corpus) -> String {
        let origins: BTreeSet<_> = self
            .rules
            .iter()
            .map(|r| r.origin.as_str())
            .filter(|origin| self.effective_scopes(origin).contains(&scope))
            .collect();
        let digests: Vec<_> = origins
            .into_iter()
            .map(|origin| (origin, self.origin_scope_digest(origin, scope)))
            .collect();
        hex::encode(Sha256::digest(
            serde_json::to_vec(&digests).expect("serializable policy digests"),
        ))
    }
}

/// Read and validate the current policy and return its scope-specific revisions.
pub fn verified_policy_revisions(path: &Path) -> io::Result<(String, String)> {
    let policy = MemoryPolicy::load(path)?;
    Ok((policy.fleet_policy_digest(), policy.owner_policy_digest()))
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

    if !projects.is_empty()
        && let Some(root) = &options.received_dir
    {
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
                Ok((docs, redactor)) => {
                    let revision = scope_revision(docs.values(), &redactor, "phase1");
                    report.indexed += docs.len();
                    reconcile(conn, &source_id, &host, machine, &revision, docs)?;
                }
                Err(_) => {
                    unavailable(conn, &source_id, &host)?;
                    report.unavailable += 1;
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
    tx.execute(
        "DELETE FROM source_cursors WHERE source_kind='memory_policy'",
        [],
    )?;
    tx.commit()?;
    Ok(report)
}

fn index_with_policy(
    conn: &mut Connection,
    options: &MemoryOptions,
    policy: &MemoryPolicy,
) -> Result<MemoryReport> {
    let excluded: BTreeSet<_> = options.exclude_machines.iter().cloned().collect();
    let _revoked = revoke_policy_changes(conn, policy, &excluded)?;
    let mut active = BTreeSet::new();
    let mut report = MemoryReport::default();
    for machine in policy
        .rules
        .iter()
        .map(|r| r.origin.clone())
        .collect::<BTreeSet<_>>()
    {
        if excluded.contains(&machine) || !semon_sessions::is_machine_name(&machine) {
            continue;
        }
        let id = identity(&["memory", "received", &machine]);
        let scopes = policy.effective_scopes(&machine);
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
        let projects = policy.effective_projects(&machine);
        let snapshot = machine_dir
            .as_ref()
            .ok_or_else(|| invalid("received memory root is not configured"))
            .and_then(|dir| {
                received_snapshot_scoped(&dir.join("memory"), &projects, |path| {
                    policy.classify(&machine, path)
                })
            });
        match snapshot {
            Ok(mut snapshot) => {
                let mut docs = BTreeMap::new();
                let mut unavailable_scopes = BTreeSet::new();
                for corpus in [Corpus::Fleet, Corpus::OwnerLog] {
                    let result = if corpus == Corpus::Fleet {
                        &mut snapshot.fleet
                    } else {
                        &mut snapshot.owner
                    };
                    match std::mem::replace(result, Err(invalid("scope snapshot consumed"))) {
                        Ok(scope_docs) => {
                            report.indexed += scope_docs.len();
                            docs.extend(scope_docs);
                        }
                        Err(_) => {
                            if policy.effective_scopes(&machine).contains(&corpus) {
                                unavailable_scopes.insert(corpus);
                                report.unavailable += 1;
                            }
                        }
                    }
                }
                let fleet_revision = scope_revision(
                    docs.values()
                        .filter(|doc| policy.classify(&machine, &doc.path) == Some(Corpus::Fleet)),
                    &snapshot.redactor,
                    &policy.origin_scope_digest(&machine, Corpus::Fleet),
                );
                let owner_revision = scope_revision(
                    docs.values().filter(|doc| {
                        policy.classify(&machine, &doc.path) == Some(Corpus::OwnerLog)
                    }),
                    &snapshot.redactor,
                    &policy.origin_scope_digest(&machine, Corpus::OwnerLog),
                );
                reconcile_policy(
                    conn,
                    PolicySource {
                        id: &id,
                        host: &host,
                        origin: &machine,
                        origin_key: &machine,
                    },
                    (&fleet_revision, &owner_revision),
                    docs,
                    policy,
                    &unavailable_scopes,
                )?;
            }
            Err(_) => {
                mark_configured_unavailable(conn, &id, &host, policy, &machine)?;
                report.unavailable += 1;
            }
        }
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    cleanup_stale(&tx, &active)?;
    for (scope, digest) in [
        ("fleet", policy.fleet_policy_digest()),
        ("owner_log", policy.owner_policy_digest()),
    ] {
        let blocked: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM source_cursors WHERE source_kind='memory' AND scope=?1 AND state!='ready')", [scope], |r| r.get(0))?;
        let state = if blocked { "unavailable" } else { "ready" };
        tx.execute("INSERT INTO source_cursors(source_id,host,source_kind,scope,state,received_cursor,received_at_ms,indexed_cursor,indexed_at_ms) VALUES('memory:policy','memory-policy','memory_policy',?1,?2,?3,?4,?3,?4) ON CONFLICT(source_id,scope) DO UPDATE SET state=excluded.state,received_cursor=excluded.received_cursor,received_at_ms=excluded.received_at_ms,indexed_cursor=excluded.indexed_cursor,indexed_at_ms=excluded.indexed_at_ms", params![scope, state, if blocked {None} else {Some(digest.as_str())}, if blocked { None } else { epoch_ms(SystemTime::now()) }])?;
    }
    tx.commit()?;
    Ok(report)
}

fn scope_revision<'a>(
    docs: impl Iterator<Item = &'a FileDoc>,
    redactor: &str,
    policy_digest: &str,
) -> String {
    let mut hash = Sha256::new();
    for doc in docs {
        hash_field(&mut hash, doc.path.as_bytes());
        hash_field(&mut hash, doc.digest.as_bytes());
        hash_field(&mut hash, &doc.bytes.to_be_bytes());
        hash_field(&mut hash, &doc.mtime_ms.to_be_bytes());
    }
    hash_field(&mut hash, redactor.as_bytes());
    hash_field(&mut hash, policy_digest.as_bytes());
    hex::encode(hash.finalize())
}

fn revoke_policy_changes(
    conn: &mut Connection,
    policy: &MemoryPolicy,
    excluded: &BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let origins: BTreeMap<String, String> = policy
        .rules
        .iter()
        .map(|rule| {
            (
                identity(&["memory", "received", &rule.origin]),
                rule.origin.clone(),
            )
        })
        .collect();
    let mut revoked = BTreeSet::new();
    let cursors = {
        let mut stmt =
            tx.prepare("SELECT source_id,scope FROM source_cursors WHERE source_kind='memory'")?;
        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (id, scope) in cursors {
        let admitted = origins.get(&id).is_some_and(|origin| {
            !excluded.contains(origin)
                && policy
                    .effective_scopes(origin)
                    .contains(&if scope == "owner_log" {
                        Corpus::OwnerLog
                    } else {
                        Corpus::Fleet
                    })
        });
        if !admitted {
            let corpus = if scope == "owner_log" {
                Corpus::OwnerLog
            } else {
                Corpus::Fleet
            };
            schema::delete_source(&tx, &id, corpus)?;
            tx.execute("DELETE FROM source_cursors WHERE source_id=?1 AND scope=?2 AND source_kind='memory'", params![id, scope])?;
            revoked.insert(scope);
        }
    }
    let rows = {
        let mut stmt = tx.prepare(
            "SELECT source_key,source_id,scope,path_or_link FROM documents WHERE kind='memory'",
        )?;
        stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (key, id, scope, path) in rows {
        let origin = origins.get(&id);
        let allowed_scope = origin
            .filter(|origin| !excluded.contains(*origin))
            .and_then(|origin| policy.classify(origin, &path));
        if allowed_scope.is_none_or(|corpus| corpus.as_str() != scope) {
            schema::delete(&tx, &key)?;
            revoked.insert(scope);
        }
    }
    for (scope, corpus) in [("fleet", Corpus::Fleet), ("owner_log", Corpus::OwnerLog)] {
        let revision = if corpus == Corpus::Fleet {
            policy.fleet_policy_digest()
        } else {
            policy.owner_policy_digest()
        };
        let current: Option<(String, Option<String>)> = tx.query_row("SELECT state,indexed_cursor FROM source_cursors WHERE source_id='memory:policy' AND scope=?1", [scope], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        if revoked.contains(scope)
            || current.as_ref().is_none_or(|(state, cursor)| {
                state != "ready" || cursor.as_deref() != Some(revision.as_str())
            })
        {
            tx.execute("INSERT INTO source_cursors(source_id,host,source_kind,scope,state,received_cursor,received_at_ms,indexed_cursor,indexed_at_ms) VALUES('memory:policy','memory-policy','memory_policy',?1,'pending',NULL,NULL,NULL,NULL) ON CONFLICT(source_id,scope) DO UPDATE SET state='pending',received_cursor=NULL,received_at_ms=NULL,indexed_cursor=NULL,indexed_at_ms=NULL", [scope])?;
        }
    }
    tx.commit()?;
    Ok(revoked)
}

fn mark_configured_unavailable(
    conn: &mut Connection,
    id: &str,
    host: &str,
    policy: &MemoryPolicy,
    origin: &str,
) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let scopes = policy.effective_scopes(origin);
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

fn set_unavailable(
    conn: &rusqlite::Transaction<'_>,
    id: &str,
    host: &str,
    scope: &str,
) -> rusqlite::Result<()> {
    let corpus = if scope == "owner_log" {
        "owner_log"
    } else {
        "fleet"
    };
    conn.execute("INSERT INTO source_cursors (source_id,host,source_kind,scope,state,received_cursor,received_at_ms,indexed_cursor,indexed_at_ms) VALUES (?1,?2,'memory',?3,'unavailable',NULL,NULL,NULL,NULL) ON CONFLICT(source_id,scope) DO UPDATE SET state='unavailable',host=excluded.host,received_cursor=NULL,received_at_ms=NULL,indexed_cursor=NULL,indexed_at_ms=NULL", params![id, redact_metadata(host), corpus])?;
    schema::delete_source(
        conn,
        id,
        if scope == "owner_log" {
            Corpus::OwnerLog
        } else {
            Corpus::Fleet
        },
    )?;
    Ok(())
}

fn policy_unavailable(conn: &mut Connection) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let ids = {
        let mut stmt = tx.prepare("SELECT source_id FROM source_cursors WHERE source_kind='memory' UNION SELECT DISTINCT source_id FROM documents WHERE kind='memory'")?;
        stmt.query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in ids {
        schema::delete_source(&tx, &id, Corpus::Fleet)?;
        schema::delete_source(&tx, &id, Corpus::OwnerLog)?;
        tx.execute("UPDATE source_cursors SET state='unavailable',received_cursor=NULL,received_at_ms=NULL,indexed_cursor=NULL,indexed_at_ms=NULL WHERE source_id=?1 AND source_kind='memory'", [&id])?;
    }
    tx.execute("INSERT INTO source_cursors (source_id,host,source_kind,scope,state,received_cursor,received_at_ms,indexed_cursor,indexed_at_ms) VALUES ('memory:policy','memory-policy','memory_policy','fleet','unavailable',NULL,NULL,NULL,NULL) ON CONFLICT(source_id,scope) DO UPDATE SET state='unavailable',received_cursor=NULL,received_at_ms=NULL,indexed_cursor=NULL,indexed_at_ms=NULL", [])?;
    tx.execute("INSERT INTO source_cursors (source_id,host,source_kind,scope,state,received_cursor,received_at_ms,indexed_cursor,indexed_at_ms) VALUES ('memory:policy','memory-policy','memory_policy','owner_log','unavailable',NULL,NULL,NULL,NULL) ON CONFLICT(source_id,scope) DO UPDATE SET state='unavailable',received_cursor=NULL,received_at_ms=NULL,indexed_cursor=NULL,indexed_at_ms=NULL", [])?;
    tx.commit()
}

/// Fail closed on startup when a configured policy cannot be verified.
pub fn mark_policy_unavailable_on_startup(db_path: &Path) -> Result<()> {
    if !db_path.exists() {
        return Ok(());
    }
    let mut conn = schema::open(db_path)?;
    policy_unavailable(&mut conn)?;
    Ok(())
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
}

fn reconcile_policy(
    conn: &mut Connection,
    source: PolicySource<'_>,
    revisions: (&str, &str),
    docs: BTreeMap<String, FileDoc>,
    policy: &MemoryPolicy,
    unavailable_scopes: &BTreeSet<Corpus>,
) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = epoch_ms(SystemTime::now());
    let scopes = policy.effective_scopes(source.origin);
    let expected_host = redact_metadata(source.host);
    let mut entries: BTreeMap<Corpus, Vec<(String, &FileDoc)>> = BTreeMap::new();
    for doc in docs.values() {
        if let Some(corpus) = policy.classify(source.origin, &doc.path) {
            let key = identity(&["memory", "received", source.origin_key, "claude", &doc.path]);
            entries.entry(corpus).or_default().push((key, doc));
        }
    }
    for (corpus, revision) in [
        (Corpus::Fleet, revisions.0),
        (Corpus::OwnerLog, revisions.1),
    ] {
        if unavailable_scopes.contains(&corpus) {
            set_unavailable(&tx, source.id, source.host, corpus.as_str())?;
            continue;
        }
        if !scopes.contains(&corpus) {
            schema::delete_source(&tx, source.id, corpus)?;
            tx.execute("DELETE FROM source_cursors WHERE source_id=?1 AND scope=?2 AND source_kind='memory'", params![source.id, corpus.as_str()])?;
            continue;
        }
        let current: Option<(String,String,Option<String>,Option<String>)> = tx.query_row(
            "SELECT host,state,received_cursor,indexed_cursor FROM source_cursors WHERE source_id=?1 AND scope=?2 AND source_kind='memory'",
            params![source.id, corpus.as_str()], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
        if current.is_some_and(|(host, state, received, indexed)| {
            host == expected_host
                && state == "ready"
                && received.as_deref() == Some(revision)
                && indexed.as_deref() == Some(revision)
        }) {
            continue;
        }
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
        let keys: BTreeSet<_> = entries
            .get(&corpus)
            .into_iter()
            .flatten()
            .map(|(key, _)| key.clone())
            .collect();
        let stale = {
            let mut stmt = tx.prepare("SELECT source_key FROM documents WHERE source_id=?1 AND scope=?2 AND kind='memory'")?;
            stmt.query_map(params![source.id, corpus.as_str()], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for key in stale {
            if !keys.contains(&key) {
                schema::delete(&tx, &key)?;
            }
        }
        for (key, doc) in entries.get(&corpus).into_iter().flatten() {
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
        schema::write_cursor(&tx, &cursor)?;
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
    let redactor = format!("{}", manifest.redactor_version);
    Ok((docs, redactor))
}

struct ScopeSnapshot {
    redactor: String,
    fleet: io::Result<BTreeMap<String, FileDoc>>,
    owner: io::Result<BTreeMap<String, FileDoc>>,
}

fn received_snapshot_scoped(
    dir: &Path,
    projects: &BTreeSet<String>,
    classify: impl Fn(&str) -> Option<Corpus>,
) -> io::Result<ScopeSnapshot> {
    let bytes = read_secure(&dir.join("manifest.json"), MAX_MANIFEST)?;
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(invalid)?;
    if manifest.version != 1
        || manifest.redactor_version != 1
        || manifest.generated_at.trim().is_empty()
        || chrono::DateTime::parse_from_rfc3339(&manifest.generated_at).is_err()
    {
        return Err(invalid("invalid manifest metadata"));
    }
    let mut seen = BTreeSet::new();
    for entry in &manifest.entries {
        if !valid_path(&entry.path) || !seen.insert(entry.path.clone()) {
            return Err(invalid("invalid manifest entry"));
        }
    }
    let mut fleet = BTreeMap::new();
    let mut owner = BTreeMap::new();
    let mut fleet_error = None;
    let mut owner_error = None;
    for entry in manifest.entries {
        if !projects.contains(entry.path.split('/').nth(1).unwrap_or_default()) {
            continue;
        }
        let Some(corpus) = classify(&entry.path) else {
            continue;
        };
        if !valid_sha(&entry.sha256) || entry.bytes > MAX_FILE || entry.mtime_ms < 0 {
            let error = invalid("invalid manifest entry");
            match corpus {
                Corpus::Fleet => fleet_error = Some(error),
                Corpus::OwnerLog => owner_error = Some(error),
            }
            continue;
        }
        let result = read_secure(&dir.join(&entry.path), MAX_FILE).and_then(|file| {
            if file.len() as u64 != entry.bytes
                || hex::encode(Sha256::digest(&file)) != entry.sha256
            {
                return Err(invalid("memory file digest mismatch"));
            }
            let body = String::from_utf8(file).map_err(invalid)?;
            Ok(FileDoc {
                path: entry.path.clone(),
                body,
                digest: entry.sha256.clone(),
                bytes: entry.bytes,
                mtime_ms: entry.mtime_ms,
            })
        });
        match (corpus, result) {
            (Corpus::Fleet, Ok(doc)) => {
                fleet.insert(entry.path, doc);
            }
            (Corpus::OwnerLog, Ok(doc)) => {
                owner.insert(entry.path, doc);
            }
            (Corpus::Fleet, Err(error)) => fleet_error = Some(error),
            (Corpus::OwnerLog, Err(error)) => owner_error = Some(error),
        }
    }
    Ok(ScopeSnapshot {
        redactor: manifest.redactor_version.to_string(),
        fleet: fleet_error.map_or(Ok(fleet), Err),
        owner: owner_error.map_or(Ok(owner), Err),
    })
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

fn unavailable(conn: &mut Connection, id: &str, host: &str) -> rusqlite::Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    set_unavailable(&tx, id, host, "fleet")?;
    tx.commit()?;
    Ok(())
}

fn reconcile(
    conn: &mut Connection,
    id: &str,
    host: &str,
    origin_id: &str,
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
        let key = identity(&["memory", "received", origin_id, "claude", &doc.path]);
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
