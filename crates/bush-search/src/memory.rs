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
    let stale = {
        let mut stmt = tx.prepare(
            "SELECT source_id FROM source_cursors WHERE source_kind='memory' AND scope='fleet'",
        )?;
        stmt.query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in stale {
        if !active.contains(&id) {
            schema::delete_source(&tx, &id, Corpus::Fleet)?;
            tx.execute(
                "DELETE FROM source_cursors WHERE source_id=?1 AND scope='fleet' AND source_kind='memory'",
                [&id],
            )?;
        }
    }
    tx.commit()?;
    Ok(report)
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
