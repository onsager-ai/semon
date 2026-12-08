//! Read-only ingestion of complete native Claude and Codex records.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use semon_sessions::{
    InputRoot, is_input_path, is_machine_name,
    sealed::{self, LogFile},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    Result,
    schema::{self, Corpus, Cursor, Document},
    text::redact_metadata,
};

mod extract;
mod received;
use extract::field;

const FINGERPRINT_BYTES: u64 = 4096;
const MAX_RECORD_BYTES: usize = 64 * 1024 * 1024;
const READ_BYTES: usize = 64 * 1024;

pub struct IndexOptions {
    pub received_dir: Option<PathBuf>,
    pub local_claude_dirs: Vec<PathBuf>,
    pub local_codex_dirs: Vec<PathBuf>,
    pub local_host: String,
    pub local_origin: Option<String>,
    pub exclude_machines: Vec<String>,
    pub batch_max_bytes: usize,
    pub batch_yield: Duration,
}

impl Default for IndexOptions {
    fn default() -> Self {
        Self {
            received_dir: None,
            local_claude_dirs: Vec::new(),
            local_codex_dirs: Vec::new(),
            local_host: "localhost".into(),
            local_origin: None,
            exclude_machines: Vec::new(),
            batch_max_bytes: 4 * 1024 * 1024,
            batch_yield: Duration::from_millis(25),
        }
    }
}

#[derive(Debug, Default)]
pub struct IndexReport {
    pub indexed: usize,
    pub unavailable: usize,
}

struct Carrier {
    origin: String,
    host: String,
    machine: Option<PathBuf>,
    path: PathBuf,
    relative: String,
    root: InputRoot,
}

impl Carrier {
    fn key(&self) -> String {
        identity(&[&self.origin, self.root.as_str(), &self.relative])
    }
}

struct Probe {
    carrier: Carrier,
    id: String,
    session: String,
    stream: String,
    thread: String,
    repo: Option<String>,
    stamp: Stamp,
    generation: Option<String>,
    received_at: Option<i64>,
    end: u64,
}

#[derive(PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    physical: String,
    size: u64,
    modified: Option<SystemTime>,
}

impl Stamp {
    fn of(log: &LogFile) -> io::Result<Self> {
        Self::from_metadata(&log.metadata()?)
    }

    fn from_metadata(metadata: &fs::Metadata) -> io::Result<Self> {
        if !metadata.is_file() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        #[cfg(unix)]
        let (dev, ino) = {
            use std::os::unix::fs::MetadataExt;
            (metadata.dev(), metadata.ino())
        };
        #[cfg(not(unix))]
        let (dev, ino) = (0_u64, 0_u64);
        Ok(Self {
            dev,
            ino,
            physical: identity(&[
                &dev.to_string(),
                &ino.to_string(),
                &format!("{:?}", metadata.created().ok()),
            ]),
            size: metadata.len(),
            modified: metadata.modified().ok(),
        })
    }

    fn verify(&self, path: &Path, log: &LogFile) -> io::Result<()> {
        if *self != Self::of(log)? || *self != Self::from_metadata(&fs::symlink_metadata(path)?)? {
            return Err(io::Error::other("transcript changed during indexing"));
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
struct Position {
    physical: String,
    size: u64,
    modified: Option<SystemTime>,
    generation: String,
    offset: u64,
    head: String,
    tail: String,
}

#[derive(Default)]
struct Watermarks {
    received: Option<String>,
    received_at: Option<i64>,
    indexed: Option<String>,
    indexed_at: Option<i64>,
}

struct Progress {
    position: Position,
    watermarks: Watermarks,
    carrier: String,
    state: String,
    host: String,
}

struct Pacer<F> {
    bytes_left: usize,
    batch_max: usize,
    delay: Duration,
    tick: F,
}

impl<F: FnMut(Duration) -> io::Result<()>> Pacer<F> {
    fn next_window(&mut self) -> io::Result<()> {
        if self.bytes_left == 0 {
            (self.tick)(self.delay)?;
            self.bytes_left = self.batch_max;
        }
        Ok(())
    }

    fn read(&mut self, log: &mut LogFile, buffer: &mut [u8]) -> io::Result<()> {
        let mut offset = 0;
        while offset < buffer.len() {
            self.next_window()?;
            let size = (buffer.len() - offset).min(self.bytes_left);
            log.read_exact(&mut buffer[offset..offset + size])?;
            offset += size;
            self.bytes_left -= size;
        }
        Ok(())
    }
}

/// Index the currently visible complete records. Callers serialize writer
/// passes for a database. `tick` runs before input work and receives the inter-batch delay
/// at paced boundaries.
pub fn index_pass(
    conn: &mut Connection,
    options: &IndexOptions,
    tick: impl FnMut(Duration) -> io::Result<()>,
) -> Result<IndexReport> {
    if options.batch_max_bytes == 0 {
        return Err(
            io::Error::new(io::ErrorKind::InvalidInput, "batch size must be positive").into(),
        );
    }
    let mut pacer = Pacer {
        bytes_left: options.batch_max_bytes,
        batch_max: options.batch_max_bytes,
        delay: options.batch_yield,
        tick,
    };
    (pacer.tick)(Duration::ZERO)?;
    let (carriers, excluded) = discover(options)?;
    remove_excluded(conn, &excluded)?;
    let mut report = IndexReport::default();
    let mut candidates = BTreeMap::<String, Probe>::new();
    for carrier in carriers {
        (pacer.tick)(Duration::ZERO)?;
        let key = carrier.key();
        match inspect(carrier, &mut pacer) {
            Ok(Some(probe)) => {
                // Active and archived copies can coexist. Use the longest
                // observed copy and prefer the active carrier on equal length.
                let replace = candidates.get(&probe.id).is_none_or(|previous| {
                    (
                        probe.end,
                        !probe.carrier.relative.starts_with("archived_sessions/"),
                        &probe.carrier.path,
                    ) > (
                        previous.end,
                        !previous.carrier.relative.starts_with("archived_sessions/"),
                        &previous.carrier.path,
                    )
                });
                if replace {
                    candidates.insert(probe.id.clone(), probe);
                }
            }
            Ok(None) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error.into()),
            Err(_) => {
                report.unavailable += 1;
                // Leave the last committed rows in place. An unqualified
                // carrier cannot supply a new received watermark.
                conn.execute(
                    "UPDATE source_cursors SET state='unavailable', received_cursor=NULL,
                       received_at_ms=NULL WHERE scope='fleet' AND source_id IN
                       (SELECT source_id FROM transcript_progress WHERE carrier=?1)",
                    [&key],
                )?;
            }
        }
    }

    let observed: BTreeSet<_> = candidates.keys().cloned().collect();
    for probe in candidates.into_values() {
        (pacer.tick)(Duration::ZERO)?;
        match index_source(conn, &probe, &observed, &mut pacer) {
            Ok(()) => report.indexed += 1,
            Err(error)
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() != io::ErrorKind::Interrupted) =>
            {
                report.unavailable += 1;
                mark_unavailable(conn, &probe.id)?;
            }
            Err(error) => return Err(error),
        }
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let missing = {
        let mut stmt = tx.prepare("SELECT source_id FROM transcript_progress")?;
        stmt.query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for id in missing {
        if !observed.contains(&id) {
            tx.execute(
                "UPDATE source_cursors SET state='unavailable', received_cursor=NULL, received_at_ms=NULL
                 WHERE scope='fleet' AND source_id=?1 AND state!='unavailable'",
                [&id],
            )?;
        }
    }
    tx.commit()?;
    Ok(report)
}

fn discover(options: &IndexOptions) -> io::Result<(Vec<Carrier>, BTreeSet<String>)> {
    let mut carriers = Vec::new();
    let mut excluded = BTreeSet::new();
    if let Some(root) = &options.received_dir {
        let machines = root.join("machines");
        let registry_path = root.join("enrollment/registry.json");
        let registry = match semon_sessions::open_read_only_input(&registry_path) {
            Ok(file) => {
                use semon_sessions::received_registry::{REGISTRY_CAP, machines_from_bytes};
                let mut contents = Vec::new();
                file.take(REGISTRY_CAP + 1).read_to_end(&mut contents)?;
                machines_from_bytes(&contents)?
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        match fs::symlink_metadata(&machines) {
            Ok(metadata) if metadata.is_dir() => {
                for entry in fs::read_dir(&machines)? {
                    let entry = entry?;
                    let name = entry.file_name();
                    let Some(id) = name.to_str().filter(|id| is_machine_name(id)) else {
                        continue;
                    };
                    match entry.file_type() {
                        Ok(kind) if kind.is_dir() => {}
                        Ok(_) => continue,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(error),
                    }
                    let machine_dir = entry.path();
                    let owner_name = registry
                        .iter()
                        .find(|machine| machine.directory == id)
                        .and_then(|machine| machine.owner_name.as_deref());
                    let hostname = received_hostname(&machine_dir);
                    let origin = identity(&["received", id]);
                    if options.exclude_machines.iter().any(|name| {
                        id == name
                            || [owner_name, hostname.as_deref()]
                                .into_iter()
                                .flatten()
                                .any(|alias| alias.trim().eq_ignore_ascii_case(name))
                    }) {
                        excluded.insert(origin);
                        continue;
                    }
                    let host = owner_name.or(hostname.as_deref()).unwrap_or(id);
                    for harness in [InputRoot::Claude, InputRoot::Codex] {
                        add_home(
                            &mut carriers,
                            &machine_dir.join(harness.as_str()),
                            harness,
                            &origin,
                            host,
                            Some(&machine_dir),
                        )?;
                    }
                }
            }
            Ok(_) => {
                return Err(io::Error::other(
                    "received machines must be a real directory",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        // An excluded machine may already be offline or absent.
        excluded.extend(
            options
                .exclude_machines
                .iter()
                .filter(|id| is_machine_name(id))
                .map(|id| identity(&["received", id])),
        );
    }
    let local_id = options
        .local_origin
        .as_deref()
        .unwrap_or(&options.local_host);
    let origin = identity(&["local", local_id]);
    for (homes, harness) in [
        (&options.local_claude_dirs, InputRoot::Claude),
        (&options.local_codex_dirs, InputRoot::Codex),
    ] {
        for home in homes {
            add_home(
                &mut carriers,
                home,
                harness,
                &origin,
                &options.local_host,
                None,
            )?;
        }
    }
    Ok((carriers, excluded))
}

fn received_hostname(dir: &Path) -> Option<String> {
    // Read the display field directly. The full native facts loader can
    // repair its derived index, which this process does not own.
    #[derive(Deserialize)]
    struct DisplayFacts {
        hostname: String,
    }
    let file = semon_sessions::open_read_only_input(&dir.join("facts.json")).ok()?;
    let mut bytes = Vec::new();
    file.take(16 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > 16 * 1024 * 1024 {
        return None;
    }
    let facts: DisplayFacts = serde_json::from_slice(&bytes).ok()?;
    let host = facts.hostname.trim();
    ((1..=253).contains(&host.len())
        && !host
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '~'))
    .then(|| host.to_owned())
}

fn add_home(
    carriers: &mut Vec<Carrier>,
    home: &Path,
    root: InputRoot,
    origin: &str,
    host: &str,
    machine: Option<&Path>,
) -> io::Result<()> {
    if fs::symlink_metadata(home).is_ok_and(|metadata| !metadata.is_dir()) {
        return Ok(());
    }
    let roots: &[&str] = match root {
        InputRoot::Claude => &["projects"],
        InputRoot::Codex => &["sessions", "archived_sessions"],
        InputRoot::Copilot => unreachable!("transcript inventory is Claude and Codex only"),
    };
    let mut pending: Vec<_> = roots.iter().map(|root| (*root).to_owned()).collect();
    while let Some(relative) = pending.pop() {
        let path = home.join(&relative);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        }
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let relative = format!("{relative}/{name}");
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if kind.is_dir() && !sealed::is_seal_dir_name(name) && relative.split('/').count() < 12
            {
                pending.push(relative);
            } else if kind.is_file()
                && relative.ends_with(".jsonl")
                && is_input_path(root.as_str(), &relative)
            {
                carriers.push(Carrier {
                    origin: origin.into(),
                    host: host.into(),
                    machine: machine.map(Path::to_owned),
                    path: entry.path(),
                    relative,
                    root,
                });
            }
        }
    }
    Ok(())
}

fn inspect(
    carrier: Carrier,
    pacer: &mut Pacer<impl FnMut(Duration) -> io::Result<()>>,
) -> io::Result<Option<Probe>> {
    let mut log = LogFile::open(&carrier.path)?;
    let stamp = Stamp::of(&log)?;
    let proof = if let Some(machine) = &carrier.machine {
        Some(received::watermark(
            machine, &carrier, &stamp, &mut log, pacer,
        )?)
    } else {
        None
    };
    let end = complete_end(&mut log, stamp.size, pacer)?;
    if end == 0 {
        return Ok(None);
    }
    let header = read_header(&mut log, end, pacer)?;
    stamp.verify(&carrier.path, &log)?;
    let path = Path::new(&carrier.relative);
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    let (session, stream, thread) = match carrier.root {
        InputRoot::Claude => {
            let session = field(&header, "sessionId").unwrap_or(stem).to_owned();
            let parent = path
                .parent()
                .filter(|parent| parent.ends_with("subagents"))
                .and_then(Path::parent)
                .and_then(Path::file_name)
                .and_then(|part| part.to_str());
            let stream = identity(&[parent.unwrap_or(""), stem]);
            let thread = parent.unwrap_or(&session).to_owned();
            (session, stream, thread)
        }
        InputRoot::Codex => {
            let id = (field(&header, "type") == Some("session_meta"))
                .then(|| field(&header["payload"], "id"))
                .flatten()
                .map(str::to_owned)
                .or_else(|| extract::codex_filename_id(stem).map(str::to_owned))
                .ok_or_else(|| io::Error::other("Codex rollout lacks a native thread ID"))?;
            (id.clone(), String::new(), id)
        }
        InputRoot::Copilot => unreachable!("transcript inventory is Claude and Codex only"),
    };
    let id = identity(&[&carrier.origin, carrier.root.as_str(), &session, &stream]);
    let repo = extract::repo(&header).map(str::to_owned);
    let received_at = proof.as_ref().and_then(|proof| epoch_ms(proof.received_at));
    let generation = proof.map(|proof| proof.generation);
    Ok(Some(Probe {
        carrier,
        id,
        session,
        stream,
        thread,
        repo,
        stamp,
        generation,
        received_at,
        end,
    }))
}

fn complete_end(
    log: &mut LogFile,
    mut size: u64,
    pacer: &mut Pacer<impl FnMut(Duration) -> io::Result<()>>,
) -> io::Result<u64> {
    if size == 0 {
        return Ok(0);
    }
    log.seek(SeekFrom::Start(size - 1))?;
    let mut last = [0];
    pacer.read(log, &mut last)?;
    if last[0] == b'\n' {
        return Ok(size);
    }
    size -= 1;
    let mut buffer = [0; 4096];
    while size > 0 {
        let count = size.min(buffer.len() as u64) as usize;
        size -= count as u64;
        log.seek(SeekFrom::Start(size))?;
        pacer.read(log, &mut buffer[..count])?;
        if let Some(end) = buffer[..count].iter().rposition(|byte| *byte == b'\n') {
            return Ok(size + end as u64 + 1);
        }
    }
    Ok(0)
}

fn read_header(
    log: &mut LogFile,
    end: u64,
    pacer: &mut Pacer<impl FnMut(Duration) -> io::Result<()>>,
) -> io::Result<Value> {
    log.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    while (bytes.len() as u64) < end {
        let count = (end - bytes.len() as u64).min(buffer.len() as u64) as usize;
        pacer.read(log, &mut buffer[..count])?;
        if let Some(newline) = buffer[..count].iter().position(|byte| *byte == b'\n') {
            bytes.extend_from_slice(&buffer[..newline]);
            return Ok(serde_json::from_slice(&bytes).unwrap_or(Value::Null));
        }
        extend_record(&mut bytes, &buffer[..count])?;
    }
    Err(io::Error::other("missing complete transcript header"))
}

fn extend_record(record: &mut Vec<u8>, bytes: &[u8]) -> io::Result<()> {
    if record.len() + bytes.len() > MAX_RECORD_BYTES {
        return Err(io::Error::other("native transcript record exceeds 64 MiB"));
    }
    record.extend_from_slice(bytes);
    Ok(())
}

fn identity(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part.as_bytes());
    }
    hex::encode(hash.finalize())
}

fn epoch_ms(time: SystemTime) -> Option<i64> {
    i64::try_from(time.duration_since(UNIX_EPOCH).ok()?.as_millis()).ok()
}

fn previous(conn: &Connection, id: &str) -> Result<Option<Progress>> {
    let row = conn
        .query_row(
            "SELECT p.position, p.carrier, c.state, c.host, c.received_cursor, c.received_at_ms,
                c.indexed_cursor, c.indexed_at_ms
         FROM transcript_progress p JOIN source_cursors c
           ON c.source_id=p.source_id AND c.scope='fleet' WHERE p.source_id=?1",
            [id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    Watermarks {
                        received: row.get(4)?,
                        received_at: row.get(5)?,
                        indexed: row.get(6)?,
                        indexed_at: row.get(7)?,
                    },
                ))
            },
        )
        .optional()?;
    let Some((position, carrier, state, host, watermarks)) = row else {
        return Ok(None);
    };
    Ok(Some(Progress {
        position: serde_json::from_str(&position)?,
        watermarks,
        carrier,
        state,
        host,
    }))
}

fn fingerprints(
    log: &mut LogFile,
    offset: u64,
    pacer: &mut Pacer<impl FnMut(Duration) -> io::Result<()>>,
) -> io::Result<(String, String)> {
    let window = offset.min(FINGERPRINT_BYTES);
    let mut bytes = [0; FINGERPRINT_BYTES as usize];
    let buffer = &mut bytes[..window as usize];
    log.seek(SeekFrom::Start(0))?;
    pacer.read(log, buffer)?;
    let head = hex::encode(Sha256::digest(&*buffer));
    if offset > window {
        log.seek(SeekFrom::Start(offset - window))?;
        pacer.read(log, buffer)?;
    }
    Ok((head, hex::encode(Sha256::digest(&*buffer))))
}

struct PendingDocument {
    key: String,
    kind: &'static str,
    thread: String,
    repo: Option<String>,
    authored_at_ms: Option<i64>,
    text: String,
}

fn collect_record(
    probe: &Probe,
    byte_offset: u64,
    bytes: &[u8],
    documents: &mut Vec<PendingDocument>,
) -> io::Result<()> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(());
    }
    let record: Value = serde_json::from_slice(bytes)
        .map_err(|_| io::Error::other("malformed complete transcript record"))?;
    let harness = probe.carrier.root.as_str();
    let session = if harness == "claude" {
        field(&record, "sessionId").unwrap_or(&probe.session)
    } else {
        &probe.session
    };
    let explicit_event = if harness == "claude" {
        field(&record, "uuid")
    } else {
        field(&record, "id")
            .or_else(|| field(&record["payload"], "id"))
            .or_else(|| field(&record["payload"], "call_id"))
    };
    let record_offset = byte_offset.to_string();
    let (event_type, event_stream, event) = explicit_event.map_or(
        ("offset", probe.stream.as_str(), record_offset.as_str()),
        |event| ("native", probe.stream.as_str(), event),
    );
    let thread = if harness == "claude" && probe.thread == probe.session {
        session
    } else {
        &probe.thread
    };
    let repo = extract::repo(&record).or(probe.repo.as_deref());
    let authored_at_ms = extract::authored_at(&record);
    for part in extract::parts(harness, &record) {
        if !part.text.trim().is_empty() {
            documents.push(PendingDocument {
                key: identity(&[
                    &probe.carrier.origin,
                    harness,
                    session,
                    event_type,
                    event_stream,
                    event,
                    part.kind,
                    &part.index.to_string(),
                ]),
                kind: part.kind,
                thread: thread.to_owned(),
                repo: repo.map(str::to_owned),
                authored_at_ms,
                text: part.text,
            });
        }
    }
    Ok(())
}

fn index_source(
    conn: &mut Connection,
    probe: &Probe,
    observed: &BTreeSet<String>,
    pacer: &mut Pacer<impl FnMut(Duration) -> io::Result<()>>,
) -> Result<()> {
    let mut log = LogFile::open(&probe.carrier.path)?;
    probe.stamp.verify(&probe.carrier.path, &log)?;
    let physical = identity(&[
        &probe.stamp.physical,
        probe.generation.as_deref().unwrap_or(""),
    ]);
    let carrier = probe.carrier.key();
    let display_path = format!("{}/{}", probe.carrier.root.as_str(), probe.carrier.relative);
    let host = redact_metadata(&probe.carrier.host);
    let prior = previous(conn, &probe.id)?;
    let mut offset = 0;
    if let Some(prior) = &prior {
        let position = &prior.position;
        if position.physical == physical
            && position.offset <= probe.end
            && position.size <= probe.stamp.size
            && (position.size != probe.stamp.size || position.modified == probe.stamp.modified)
        {
            let (head, tail) = fingerprints(&mut log, position.offset, pacer)?;
            if head == position.head && tail == position.tail {
                offset = position.offset;
            }
        }
    }
    let mut reset = offset == 0 && prior.is_some();
    let generation = if offset == 0 {
        identity(&[
            &physical,
            prior.as_ref().map_or("", |old| &old.position.generation),
        ])
    } else {
        prior
            .as_ref()
            .expect("resume has a committed position")
            .position
            .generation
            .clone()
    };

    let target = format!("{generation}:{}", probe.end);
    let mut watermarks = prior
        .as_ref()
        .filter(|_| !reset)
        .map(|old| Watermarks {
            received: old.watermarks.received.clone(),
            received_at: old.watermarks.received_at,
            indexed: old.watermarks.indexed.clone(),
            indexed_at: old.watermarks.indexed_at,
        })
        .unwrap_or_default();
    let received_at = if watermarks.received.as_deref() == Some(&target) {
        watermarks.received_at
    } else {
        probe.received_at.or_else(|| epoch_ms(SystemTime::now()))
    };
    watermarks.received = Some(target);
    watermarks.received_at = received_at;

    let writer = BatchWriter {
        probe,
        observed,
        display_path: &display_path,
        host: &host,
        carrier: &carrier,
    };
    if offset == probe.end {
        let prior = prior
            .as_ref()
            .expect("nonempty completed source has progress");
        if prior.carrier != carrier || prior.state != "ready" || prior.host != host {
            watermarks.indexed = watermarks.received.clone();
            watermarks.indexed_at = if prior.watermarks.indexed == watermarks.indexed {
                prior.watermarks.indexed_at.or(received_at)
            } else {
                received_at
            };
            writer.commit(conn, &prior.position, &watermarks, &[], false)?;
        }
        return Ok(());
    }

    log.seek(SeekFrom::Start(offset))?;
    let mut end = offset;
    let mut line = Vec::new();
    let mut documents = Vec::new();
    let mut record_start = offset;
    let mut buffer = vec![0; READ_BYTES];
    while end < probe.end {
        pacer.next_window()?;
        let size = (probe.end - end)
            .min(buffer.len() as u64)
            .min(pacer.bytes_left as u64) as usize;
        pacer.read(&mut log, &mut buffer[..size])?;
        for piece in buffer[..size].split_inclusive(|byte| *byte == b'\n') {
            end += piece.len() as u64;
            if let Some(record) = piece.strip_suffix(b"\n") {
                extend_record(&mut line, record)?;
                collect_record(probe, record_start, &line, &mut documents)?;
                line.clear();
                record_start = end;
            } else {
                extend_record(&mut line, piece)?;
            }
        }
        if record_start == offset || (end < probe.end && pacer.bytes_left != 0) {
            continue;
        }
        let (head, tail) = fingerprints(&mut log, record_start, pacer)?;
        probe.stamp.verify(&probe.carrier.path, &log)?;
        if record_start == probe.end {
            watermarks.indexed = watermarks.received.clone();
            watermarks.indexed_at = received_at;
        }
        let position = Position {
            physical: physical.clone(),
            size: probe.stamp.size,
            modified: probe.stamp.modified,
            generation: generation.clone(),
            offset: record_start,
            head,
            tail,
        };
        writer.commit(conn, &position, &watermarks, &documents, reset)?;
        reset = false;
        documents.clear();
        offset = record_start;
        log.seek(SeekFrom::Start(end))?;
    }
    Ok(())
}

struct BatchWriter<'a> {
    probe: &'a Probe,
    observed: &'a BTreeSet<String>,
    display_path: &'a str,
    host: &'a str,
    carrier: &'a str,
}

impl BatchWriter<'_> {
    fn commit(
        &self,
        conn: &mut Connection,
        position: &Position,
        watermarks: &Watermarks,
        documents: &[PendingDocument],
        reset: bool,
    ) -> Result<()> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = &self.probe.id;
        if reset {
            schema::delete_source(&tx, id, Corpus::Fleet)?;
        }
        let displaced = {
            let mut stmt = tx.prepare(
                "SELECT source_id FROM transcript_progress WHERE carrier=?1 AND source_id!=?2",
            )?;
            stmt.query_map(params![self.carrier, id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for old in displaced {
            if !self.observed.contains(&old) {
                forget(&tx, &old)?;
            }
        }
        let cursor = Cursor {
            source_id: id,
            host: self.host,
            source_kind: "transcript",
            corpus: Corpus::Fleet,
            received_cursor: watermarks.received.as_deref(),
            received_at_ms: watermarks.received_at,
            indexed_cursor: watermarks.indexed.as_deref(),
            indexed_at_ms: watermarks.indexed_at,
            state: if position.offset == self.probe.end {
                "ready"
            } else {
                "pending"
            },
        };
        let display_path = redact_metadata(self.display_path);
        tx.execute(
            "UPDATE documents SET path_or_link=?1, host=?2
             WHERE source_id=?3 AND scope='fleet' AND (path_or_link!=?1 OR host!=?2)",
            params![display_path, self.host, id],
        )?;
        for doc in documents {
            schema::upsert(
                &tx,
                &cursor,
                &Document {
                    source_key: &doc.key,
                    kind: doc.kind,
                    thread: Some(&doc.thread),
                    repo: doc.repo.as_deref(),
                    path_or_link: &display_path,
                    authored_at_ms: doc.authored_at_ms,
                    text: &doc.text,
                },
            )?;
        }
        schema::write_cursor(&tx, &cursor)?;
        tx.execute(
            "INSERT INTO transcript_progress (source_id, origin, carrier, position)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(source_id) DO UPDATE SET carrier=excluded.carrier, position=excluded.position",
            params![id, self.probe.carrier.origin, self.carrier, serde_json::to_string(position)?],
        )?;
        tx.commit()?;
        Ok(())
    }
}

fn mark_unavailable(conn: &Connection, id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE source_cursors SET state='unavailable', received_cursor=NULL, received_at_ms=NULL
         WHERE scope='fleet' AND source_id=?1 AND state!='unavailable'",
        [id],
    )?;
    Ok(())
}

fn forget(tx: &rusqlite::Transaction<'_>, id: &str) -> rusqlite::Result<()> {
    schema::delete_source(tx, id, Corpus::Fleet)?;
    tx.execute(
        "DELETE FROM source_cursors WHERE source_id=?1 AND scope='fleet'",
        [id],
    )?;
    tx.execute("DELETE FROM transcript_progress WHERE source_id=?1", [id])?;
    Ok(())
}

fn remove_excluded(conn: &mut Connection, origins: &BTreeSet<String>) -> rusqlite::Result<()> {
    if origins.is_empty() {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for origin in origins {
        let sources = {
            let mut stmt =
                tx.prepare("SELECT source_id FROM transcript_progress WHERE origin=?1")?;
            stmt.query_map([origin], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for source in sources {
            forget(&tx, &source)?;
        }
    }
    tx.commit()
}
