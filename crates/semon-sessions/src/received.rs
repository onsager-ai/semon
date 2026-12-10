//! [`ReceivedMachines`]: the machines a mirror receiver keeps under one
//! directory, `DIR/machines/<machine-id>/`, each with its `claude/` and `codex/`
//! homes (the input files, as `semon_sessions::inputs` names them) and its
//! `facts.json`.
//!
//! DIR is only read: never written, and no symbolic link is followed out of
//! a machine's directory. A machine directory that is a link is ignored, and
//! so is a home whose root (`claude/`, `claude/projects/`,
//! `claude/sessions/`, `codex/`, `codex/sessions/`, `codex/archived_sessions/`) is one. Below the roots,
//! the builder lists regular files and directories only, never links.
//!
//! A machine's directory is named as [`is_machine_name`] says; any other
//! entry is ignored, with a warning.
//!
//! The Viewer, native queries and analytics materializer share each machine's
//! Event Index and normalized facts beside `--cache`, under
//! `analytics-store/received-indexes/<machine-id>/`. Missing or unreadable
//! facts give an offline machine named after its directory. An invalid
//! hostname falls back to the directory name. Facts not rewritten for
//! [`STALE_AFTER`] make the machine offline since they were written.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{FACTS_VERSION, Facts, Options, SessionFactsWrite};

/// The largest `facts.json` read. A larger one reads as unreadable.
const FACTS_MAX: u64 = 16 * 1024 * 1024;

pub const ANTIGRAVITY_TELEMETRY_DIR: &str = "antigravity-telemetry";
pub const ANTIGRAVITY_TELEMETRY_DB: &str = "metadata.sqlite3";

/// How old a received `facts.json` may be before its machine counts as
/// offline. `semon push --watch` rewrites it every 10 seconds.
pub(crate) const STALE_AFTER: Duration = Duration::from_secs(120);

/// Whether `name` can name a received machine: 1 to 63 of `a-z`, `0-9` and
/// `-`. A receiver names machines' directories with it, and the viewer
/// serves only directories so named.
pub fn is_machine_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// Whether a received hostname can name a machine in the union: 1 to 253
/// bytes, with no control character, whitespace or `~` (the union's own
/// separator).
fn is_hostname(name: &str) -> bool {
    (1..=253).contains(&name.len())
        && !name
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '~')
}

/// The machines under `DIR/machines/`, as a receiver writes them. A
/// [`crate::ViewerCore`] made [`with_received`](crate::ViewerCore::with_received)
/// follows them: a machine added while it serves is served from the next
/// request on.
#[derive(Clone, Debug)]
pub struct ReceivedMachines {
    dir: PathBuf,
    options: Options,
    state: PathBuf,
}

/// Native analytics input resolved from one enrolled receiver directory.
pub struct ReceivedAnalyticsSource {
    pub id: String,
    pub owner_name: Option<String>,
    pub hostname: Option<String>,
    pub origin_identity: Option<semon_asi::store::OriginIdentity>,
    pub options: Options,
    incoming_root: PathBuf,
    name: String,
}

impl ReceivedAnalyticsSource {
    pub fn t3_telemetry_path(&self) -> PathBuf {
        self.incoming_root.join("t3-telemetry.json")
    }

    /// Qualify the received ledger without following links beneath the machine.
    pub fn antigravity_telemetry_path(&self) -> io::Result<Option<PathBuf>> {
        let dir = self.incoming_root.join(ANTIGRAVITY_TELEMETRY_DIR);
        match fs::symlink_metadata(&dir) {
            Ok(metadata) if metadata.is_dir() => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
            Ok(_) => return Err(io::Error::other("Antigravity telemetry is not a directory")),
        }
        let path = dir.join(ANTIGRAVITY_TELEMETRY_DB);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_file() && metadata.len() != 0 => Ok(Some(path)),
            Ok(metadata) if metadata.is_file() => Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
            Ok(_) => Err(io::Error::other(
                "Antigravity telemetry is not a regular file",
            )),
        }
    }

    pub fn read_antigravity_telemetry(
        &self,
        path: &Path,
        namespace: &str,
        control: &crate::ProgressControl,
    ) -> io::Result<semon_asi::antigravity_telemetry::Rows> {
        use semon_asi::{
            antigravity_telemetry::{Rows, Run, Step},
            input::encode_component,
        };

        let Some(origin) = self
            .origin_identity
            .as_ref()
            .and_then(|identity| identity.analytics_namespace.as_deref())
        else {
            return Ok(Rows::default());
        };
        let sender = format!("{}/antigravity/", encode_component(origin));
        let receiver = format!("{}/antigravity/", encode_component(namespace));
        let qualify_uid = |uid: &mut String| {
            if let Some(suffix) = uid.strip_prefix(&sender) {
                *uid = format!("{receiver}{suffix}");
                true
            } else {
                false
            }
        };

        let source_error =
            |error| crate::t3_telemetry::source_error("received Antigravity telemetry", error);
        let snapshot = crate::t3_telemetry::open_source(path).map_err(source_error)?;
        control
            .install_sqlite_progress(&snapshot)
            .map_err(source_error)?;
        let mut rows = Rows::default();
        let mut runs = snapshot
            .prepare("SELECT row FROM runs ORDER BY run_id")
            .map_err(io::Error::other)?;
        let mut runs = runs.query([]).map_err(io::Error::other)?;
        while let Some(record) = runs.next().map_err(io::Error::other)? {
            control.check()?;
            let serialized: String = record.get(0).map_err(io::Error::other)?;
            let mut run: Run = serde_json::from_str(&serialized)?;
            if qualify_uid(&mut run.session_uid) {
                if let Some(turn) = &mut run.turn_uid {
                    qualify_uid(turn);
                }
                rows.runs.push(run);
            }
        }
        let mut steps = snapshot
            .prepare("SELECT row FROM steps ORDER BY session_uid, step_index")
            .map_err(io::Error::other)?;
        let mut steps = steps.query([]).map_err(io::Error::other)?;
        while let Some(record) = steps.next().map_err(io::Error::other)? {
            control.check()?;
            let serialized: String = record.get(0).map_err(io::Error::other)?;
            let mut step: Step = serde_json::from_str(&serialized)?;
            if qualify_uid(&mut step.session_uid) {
                rows.transcript_steps.push(step);
            }
        }
        Ok(rows)
    }

    pub fn magpie_cache_receipts_path(&self) -> PathBuf {
        self.incoming_root.join(crate::MAGPIE_CACHE_RECEIPTS_FILE)
    }

    /// Publish current receiver facts to the shared index's facts path.
    /// Call while holding the analytics writer lock for this cache.
    pub fn sync_analytics_facts(&self) -> io::Result<()> {
        let path = self
            .options
            .facts
            .as_deref()
            .expect("received analytics facts path");
        let lock = SessionFactsWrite::lock_for_write(&self.options)?;
        let Ok((facts, stale_since)) = read_incoming_facts(&self.incoming_root) else {
            return Ok(());
        };
        let facts = normalize_facts(facts, &self.name, stale_since);
        // Runtime-only changes are published by the Viewer, which also
        // journals its runtime dependencies against this shared facts copy.
        if read_facts(path).is_ok_and(|old| {
            old.version == facts.version
                && old.analytics_namespace == facts.analytics_namespace
                && old.host_id == facts.host_id
                && old.hostname == facts.hostname
                && old.home == facts.home
                && old.offline_since == facts.offline_since
                && old.repos == facts.repos
                && old.repo_ids == facts.repo_ids
                && old.codex_rollouts == facts.codex_rollouts
                && old.codex_provisional_rollouts == facts.codex_provisional_rollouts
        }) {
            return Ok(());
        }
        let intent =
            SessionFactsWrite::begin_observed_locked(&self.options, &self.id, &facts, lock)?;
        crate::write_facts(path, &facts)?;
        intent.complete()
    }
}

/// A `facts.json` as one pass saw it, without reading it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FactsSeen {
    Missing,
    /// There, but not a regular file (a link, a directory).
    NotFile,
    /// A regular file: its length, modification time (ns), device and
    /// inode.
    File(u64, u128, u64, u64),
}

/// What one pass saw of a machine's directory: which homes can be read,
/// and its facts file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Seen {
    pub(crate) claude: bool,
    pub(crate) codex: bool,
    pub(crate) copilot: bool,
    pub(crate) facts: FactsSeen,
    /// The facts file is older than [`STALE_AFTER`].
    pub(crate) stale: bool,
    pub(crate) machine: crate::received_registry::ReceivedMachine,
}

/// Every entry of `DIR/machines/`, by name: a machine, or `None` for an
/// entry that isn't one (a file, a link, a name that can't be a machine's).
/// An entry that isn't a machine is keyed by its name escaped for a
/// terminal (`{:?}`), which no machine's name can be.
pub(crate) type Listing = BTreeMap<String, Option<Seen>>;

impl ReceivedMachines {
    /// The machines under `dir/machines/`. Each is read with `options`' window
    /// (`since`, `all`, `session`, `scan_window`); its homes, facts and
    /// cache are its own. Nothing is read until a core asks.
    pub fn new(dir: impl Into<PathBuf>, options: &Options) -> Self {
        let dir = dir.into();
        let state = options
            .cache
            .parent()
            .unwrap_or(Path::new("."))
            .join("analytics-store")
            .join("received-indexes");
        Self {
            dir,
            options: options.clone(),
            state,
        }
    }

    /// The directory the machines are under: `<dir>/machines/`.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn validate_directories(&self) -> io::Result<()> {
        for directory in ["machines", "enrollment"] {
            let path = self.dir.join(directory);
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_dir() => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
                Ok(_) => {
                    return Err(io::Error::other(format!(
                        "{} is not a real directory",
                        path.display()
                    )));
                }
            }
        }
        Ok(())
    }

    fn index_cache(&self, source_key: &str) -> PathBuf {
        self.state.join(source_key).join("sessions-index.json")
    }

    /// Resolve native homes and snapshot facts without publishing a reader copy.
    pub fn analytics_sources(&self) -> io::Result<Vec<ReceivedAnalyticsSource>> {
        self.validate_directories()?;
        let mut sources = Vec::new();
        for (name, seen) in self.scan(&mut BTreeSet::new())? {
            let Some(seen) = seen else { continue };
            let incoming_root = self.dir.join("machines").join(&name);
            let observed = if matches!(seen.facts, FactsSeen::File(..)) {
                read_facts(&incoming_root.join("facts.json"))
                    .ok()
                    .filter(|facts| facts.version == FACTS_VERSION)
            } else {
                None
            };
            let hostname = observed
                .as_ref()
                .map(|facts| facts.hostname.trim())
                .filter(|name| is_hostname(name))
                .map(str::to_owned);
            let options = self.options(&name, &seen);
            let origin_identity = observed.as_ref().and_then(|facts| {
                semon_asi::store::MachineIdentity::new(
                    facts.analytics_namespace.as_deref(),
                    facts.host_id.as_deref(),
                )
                .map(|identity| identity.received(seen.machine.id.clone()))
            });
            sources.push(ReceivedAnalyticsSource {
                id: seen.machine.id,
                owner_name: seen.machine.owner_name,
                hostname,
                origin_identity,
                options,
                incoming_root,
                name,
            });
        }
        Ok(sources)
    }

    /// Resolve one receiver-verified source key to its own Event Index.
    pub fn analytics_index_for_source(&self, source_key: &str) -> io::Result<Option<PathBuf>> {
        self.validate_directories()?;
        let records = crate::received_registry::read_machines(&self.dir)?;
        let Some(machine) = records.iter().find(|machine| machine.id == source_key) else {
            return Ok(None);
        };
        let root = self.dir.join("machines").join(&machine.directory);
        match fs::symlink_metadata(root) {
            Ok(metadata) if metadata.is_dir() => Ok(Some(crate::analytics_index_path(
                &self.index_cache(&machine.id),
            ))),
            Ok(_) => Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Read only the typed cards in current received facts. No receiver Index
    /// or mirrored native log is opened by this projection.
    pub(crate) fn stream_cards(&self) -> io::Result<Vec<serde_json::Value>> {
        let mut rows = Vec::new();
        for (name, seen) in self.scan(&mut BTreeSet::new())? {
            let Some(seen) = seen else { continue };
            if !matches!(seen.facts, FactsSeen::File(..)) {
                continue;
            }
            let path = self.dir.join("machines").join(&name).join("facts.json");
            let facts = read_facts(&path)?;
            if facts.version != FACTS_VERSION {
                continue;
            }
            let host = seen.machine.owner_name.as_deref().unwrap_or_else(|| {
                let hostname = facts.hostname.trim();
                if is_hostname(hostname) {
                    hostname
                } else {
                    &name
                }
            });
            let offline = seen.stale || facts.offline_since.is_some();
            rows.extend(
                facts
                    .stream_cards
                    .into_iter()
                    .map(|card| card.with_host(host, offline)),
            );
        }
        Ok(rows)
    }

    /// One pass over `DIR/machines/`: file types and the facts file's stamp
    /// only, nothing opened.
    pub(crate) fn scan(&self, warned: &mut BTreeSet<String>) -> io::Result<Listing> {
        let mut listing = BTreeMap::new();
        let records = crate::received_registry::read_machines(&self.dir)?;
        let Ok(entries) = fs::read_dir(self.dir.join("machines")) else {
            return Ok(listing);
        };
        let now = SystemTime::now();
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
            let Some(name) = file_name
                .to_str()
                .filter(|name| is_dir && is_machine_name(name))
            else {
                listing.insert(format!("{file_name:?}"), None);
                continue;
            };
            let Some(machine) = records.iter().find(|m| m.directory == name).cloned() else {
                if warned.insert(format!("unrecorded:{name}")) {
                    eprintln!(
                        "semon: received machine {name}: {}; ignored",
                        crate::received_registry::REENROLL
                    );
                }
                continue;
            };
            warned.remove(&format!("unrecorded:{name}"));
            let root = entry.path();
            let claude = root.join("claude");
            let codex = root.join("codex");
            let facts = fs::symlink_metadata(root.join("facts.json"));
            let stale = facts.as_ref().is_ok_and(|metadata| {
                metadata
                    .modified()
                    .is_ok_and(|modified| modified + STALE_AFTER < now)
            });
            let seen = Seen {
                copilot: !is_link(&root.join("copilot"))
                    && !is_link(&root.join("copilot/session-state")),
                claude: !is_link(&claude)
                    && !is_link(&claude.join("projects"))
                    && !is_link(&claude.join("sessions")),
                codex: !is_link(&codex)
                    && !is_link(&codex.join("sessions"))
                    && !is_link(&codex.join("archived_sessions")),
                facts: match facts {
                    Err(_) => FactsSeen::Missing,
                    Ok(metadata) if !metadata.is_file() => FactsSeen::NotFile,
                    Ok(metadata) => {
                        let (dev, ino) = identity(&metadata);
                        FactsSeen::File(
                            metadata.len(),
                            metadata
                                .modified()
                                .ok()
                                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                                .map_or(0, |time| time.as_nanos()),
                            dev,
                            ino,
                        )
                    }
                },
                stale,
                machine,
            };
            listing.insert(name.to_owned(), Some(seen));
        }
        Ok(listing)
    }

    /// Machine `name`'s options: its homes under DIR (or nowhere, for a home
    /// behind a link), and its cache and facts under this reader's own
    /// directory. `proc_root` and `claude_json` are never read with facts.
    pub(crate) fn options(&self, name: &str, seen: &Seen) -> Options {
        let root = self.dir.join("machines").join(name);
        let state = self.state.join(&seen.machine.id);
        // Never created: a home that can't be read reads as empty.
        let nowhere = state.join("none");
        Options {
            claude_home: if seen.claude {
                root.join("claude")
            } else {
                nowhere.clone()
            },
            claude_json: nowhere.clone(),
            codex_home: if seen.codex {
                root.join("codex")
            } else {
                nowhere.clone()
            },
            copilot_home: if seen.copilot {
                root.join("copilot")
            } else {
                nowhere.clone()
            },
            proc_root: nowhere,
            cache: self.index_cache(&seen.machine.id),
            facts: Some(state.join("facts.json")),
            index_recovery: match &self.options.index_recovery {
                crate::IndexRecovery::Received { root: dir, custody } if dir == &self.dir => {
                    crate::IndexRecovery::Received {
                        root,
                        custody: custody.clone(),
                    }
                }
                _ => crate::IndexRecovery::Refuse,
            },
            ..self.options.clone()
        }
    }

    /// Copies machine `name`'s facts to where its options read them, and
    /// says on stderr what was wrong with them, if anything: missing or
    /// unreadable facts give an offline machine named `name`, a hostname
    /// that can't name a machine gives way to `name`, and stale facts are
    /// offline since they were written. Each warning is given once while
    /// its cause lasts (`warned` holds those given).
    pub(crate) fn copy_facts(
        &self,
        name: &str,
        seen: &Seen,
        hosts: &[String],
        warned: &mut BTreeSet<String>,
        sources: &crate::SessionSources,
    ) {
        // follow() holds its discovery mutex. Producers never acquire that
        // mutex, so the facts fence can cover observation through completion.
        let publish = |warned: &mut BTreeSet<String>| -> io::Result<()> {
            let owner = sources.custody_source(&seen.machine.id)?;
            let lock = SessionFactsWrite::lock_for_write(&owner.options)?;
            let mut warn = |kind: &str, now: bool, message: &dyn Fn() -> String| {
                let key = format!("{kind}:{name}");
                if !now {
                    warned.remove(&key);
                } else if warned.insert(key) {
                    eprintln!("semon: received machine {name}: {}", message());
                }
            };
            let root = self.dir.join("machines").join(name);
            let read = read_incoming_facts(&root);
            let problem = read.as_ref().err().map(|error| match error.kind() {
                io::ErrorKind::NotFound => "it has no facts.json".to_owned(),
                io::ErrorKind::InvalidInput => "its facts.json is not a regular file".to_owned(),
                _ => format!("its facts.json can't be read ({error})"),
            });
            warn("facts", problem.is_some(), &|| {
                format!(
                    "{}; it is shown as offline, with nothing running",
                    problem.as_deref().unwrap_or_default()
                )
            });
            let facts = match read {
                Ok((facts, stale_since)) => {
                    let hostname = facts.hostname.trim();
                    warn("hostname", !is_hostname(hostname), &|| {
                        format!(
                            "its hostname {hostname:?} can't name a machine; it is shown as {name}"
                        )
                    });
                    let stale = stale_since.is_some() && facts.offline_since.is_none();
                    let facts = normalize_facts(facts, name, stale_since);
                    warn("local", hosts.contains(&facts.hostname), &|| {
                        format!(
                            "it has this machine's hostname, {}; it is served as a separate machine \
                         (--no-local leaves this one out)",
                            facts.hostname
                        )
                    });
                    warn("stale", stale, &|| {
                        format!(
                            "its facts are over {} seconds old; it is shown as offline since they \
                         were written",
                            STALE_AFTER.as_secs()
                        )
                    });
                    facts
                }
                Err(_) => Facts {
                    version: FACTS_VERSION,
                    hostname: name.to_owned(),
                    ..Facts::default()
                }
                .offline(modified_ms(&root)),
            };
            let copy = self.state.join(&seen.machine.id).join("facts.json");
            // Identical normalized heartbeats need no new file or invalidation.
            if read_facts(&copy).is_ok_and(|previous| previous == facts) {
                return Ok(());
            }
            if !owner.storage.is_postgres() && crate::index_rebuild::needed(&owner.options)? {
                // A rebuilt Index has no previous Facts dependency to invalidate.
                // Fence this independently authorized reader copy against replay.
                return crate::write_facts(&copy, &facts);
            }
            let intent = SessionFactsWrite::begin_observed_for_owner_locked(
                owner,
                &seen.machine.id,
                &facts,
                lock,
            )?;
            crate::write_facts(&copy, &facts)?;
            intent.complete()
        };
        if let Err(error) = publish(warned) {
            eprintln!("semon: received machine {name}: can't keep its facts: {error}");
        }
    }
}

fn normalize_facts(mut facts: Facts, name: &str, stale_since: Option<i64>) -> Facts {
    let hostname = facts.hostname.trim();
    facts.hostname = if is_hostname(hostname) {
        hostname
    } else {
        name
    }
    .to_owned();
    if facts.offline_since.is_none()
        && let Some(stale_since) = stale_since
    {
        return facts.offline(stale_since);
    }
    facts
}

fn read_incoming_facts(root: &Path) -> io::Result<(Facts, Option<i64>)> {
    let (facts, metadata) = read_facts_with_metadata(&root.join("facts.json"))?;
    if facts.version != FACTS_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported facts version",
        ));
    }
    let stale_since = metadata
        .modified()
        .ok()
        .filter(|modified| *modified + STALE_AFTER < SystemTime::now())
        .map(|modified| {
            modified
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|age| i64::try_from(age.as_millis()).ok())
                .unwrap_or(0)
        });
    Ok((facts, stale_since))
}

/// A file's modification time (epoch ms), or 0.
fn modified_ms(path: &Path) -> i64 {
    fs::symlink_metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|time| i64::try_from(time.as_millis()).ok())
        .unwrap_or(0)
}

fn is_link(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
}

#[cfg(unix)]
fn identity(metadata: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

#[cfg(not(unix))]
fn identity(_: &fs::Metadata) -> (u64, u64) {
    (0, 0)
}

/// A received `facts.json`, at most [`FACTS_MAX`] bytes, read from the
/// regular file its path names (checked on the opened file). A file
/// replaced between the check and the open is read again, up to three
/// times.
pub(crate) fn read_facts(path: &Path) -> io::Result<Facts> {
    read_facts_with_metadata(path).map(|(facts, _)| facts)
}

fn read_facts_with_metadata(path: &Path) -> io::Result<(Facts, fs::Metadata)> {
    let mut attempts = 0;
    let (bytes, metadata) = loop {
        attempts += 1;
        match crate::read_regular_at_most_with_metadata(path, FACTS_MAX) {
            Err(error) if error.kind() == io::ErrorKind::InvalidInput && attempts < 3 => {}
            read => break read?,
        }
    };
    serde_json::from_slice(&bytes)
        .map(|facts| (facts, metadata))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn received_runtime_copy_journals_changes_but_not_heartbeats() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "semon-received-facts-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let incoming = root.join("input/machines/machine-aaaaaaaaaaaaaaaa");
        fs::create_dir_all(&incoming).unwrap();
        let selected = "sessions/2026/10/19/selected.jsonl";
        let log = incoming.join("codex").join(selected);
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, "{\"type\":\"session_meta\",\"timestamp\":\"2026-10-19T00:00:00Z\",\"payload\":{\"id\":\"selected\"}}\n").unwrap();
        let receiver = ReceivedMachines::new(
            root.join("input"),
            &Options {
                cache: root.join("reader/sessions-index.json"),
                all: true,
                ..Options::default()
            },
        );
        let metadata = crate::received_registry::ReceivedMachine {
            id: format!("machine-{}", "a".repeat(16)),
            directory: "machine-aaaaaaaaaaaaaaaa".into(),
            owner_name: None,
            active: true,
        };
        fs::create_dir_all(root.join("input/enrollment")).unwrap();
        fs::write(
            root.join("input/enrollment/registry.json"),
            serde_json::to_vec(&serde_json::json!({
                "format": crate::received_registry::RECEIVER_FORMAT, "machines": [metadata.clone()]
            }))
            .unwrap(),
        )
        .unwrap();
        let mut facts = Facts {
            version: FACTS_VERSION,
            hostname: "synthetic".into(),
            codex_rollouts: Some([selected.to_owned()].into()),
            ..Facts::default()
        };
        let mut warned = BTreeSet::new();
        let copy = |facts: &Facts, warned: &mut BTreeSet<String>| {
            crate::write_facts(&incoming.join("facts.json"), facts).unwrap();
            let listing = receiver.scan(&mut BTreeSet::new()).unwrap();
            let seen = listing["machine-aaaaaaaaaaaaaaaa"].as_ref().unwrap();
            let sources = crate::SessionSources::with_machines(vec![(
                metadata.id.clone(),
                receiver.options("machine-aaaaaaaaaaaaaaaa", seen),
            )]);
            receiver.copy_facts("machine-aaaaaaaaaaaaaaaa", seen, &[], warned, &sources);
            receiver.options("machine-aaaaaaaaaaaaaaaa", seen)
        };
        let options = copy(&facts, &mut warned);
        assert!(
            !crate::events::store::push_driven(&options).unwrap(),
            "facts alone must not claim a journaled Raw transport"
        );
        let evidence = crate::native_evidence::NativeEvidence::new(options.clone());
        for _ in 0..64 {
            if evidence
                .refresh_catalog(
                    &mut crate::viewer::lock(&evidence.storage.work),
                    crate::model::now_ms(),
                )
                .unwrap()
            {
                break;
            }
        }
        assert!(
            crate::source_projection_ready(&options, "codex", selected)
                .unwrap()
                .is_some(),
            "fixture did not publish its runtime owner"
        );
        drop(evidence);
        let revision = || {
            let path = crate::events::EventCache::path(&options.cache);
            rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap()
                .query_row(
                    "SELECT COALESCE((SELECT CAST(value AS INTEGER) FROM meta WHERE key='catalog_source_revision'),0)",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
        };
        let analytics = receiver.analytics_sources().unwrap().pop().unwrap();
        let facts_path = options.facts.as_ref().unwrap();
        assert_eq!(analytics.options.facts.as_ref().unwrap(), facts_path);
        let incoming_facts = incoming.join("facts.json");
        let index = crate::events::EventCache::path(&options.cache);
        let mtime = fs::metadata(&index).unwrap().modified().unwrap();
        let mut heartbeat = facts.clone();
        heartbeat.push_observation_id = Some("synthetic-heartbeat".into());
        heartbeat.push_sequence = Some(2);
        let namespace = crate::storage::Namespace::new(&metadata.id).unwrap();
        crate::events::store::BEFORE_STORAGE_INIT.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(|| panic!("heartbeat opened an Index writer")));
        });
        analytics.sync_analytics_facts().unwrap();
        crate::events::store::enqueue_facts(&options, &namespace, &facts, &heartbeat, false)
            .unwrap();
        heartbeat.proc_starts.insert(42, 99);
        crate::write_facts(&incoming_facts, &heartbeat).unwrap();
        analytics.sync_analytics_facts().unwrap();
        assert!(crate::events::store::BEFORE_STORAGE_INIT.take().is_some());
        assert_eq!(fs::metadata(&index).unwrap().modified().unwrap(), mtime);
        assert_eq!(read_facts(facts_path).unwrap(), facts);

        let previous = revision();
        facts.hostname = "analytics-host".into();
        crate::write_facts(&incoming_facts, &facts).unwrap();
        analytics.sync_analytics_facts().unwrap();
        assert_eq!(read_facts(facts_path).unwrap(), facts);
        assert!(revision() > previous, "hostname change lost invalidation");

        let before = revision();
        facts.codex_locks.insert("selected".into(), 42);
        facts.proc_starts.insert(42, 100);
        copy(&facts, &mut warned);
        let changed = revision();
        assert!(
            changed > before,
            "received runtime bypassed durable facts invalidation"
        );
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            fs::metadata(facts_path).unwrap().ino()
        };
        copy(&facts, &mut warned);
        assert_eq!(revision(), changed, "heartbeat dirtied unchanged facts");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(fs::metadata(facts_path).unwrap().ino(), inode);
        }
        facts.proc_starts.insert(42, 101);
        copy(&facts, &mut warned);
        assert!(revision() > changed, "process replacement was lost");
        let evidence = crate::native_evidence::NativeEvidence::new(options.clone());
        for _ in 0..64 {
            if evidence
                .refresh_catalog(
                    &mut crate::viewer::lock(&evidence.storage.work),
                    crate::model::now_ms(),
                )
                .unwrap()
            {
                break;
            }
        }
        // Reference transport appends Raw without SessionSourceWrite. A
        // byte-identical facts heartbeat must not disable ordinary discovery.
        use std::io::Write;
        let appended = b"{\"type\":\"response_item\",\"timestamp\":\"2026-10-19T00:00:01Z\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"synthetic reference append\"}]}}\n";
        fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(appended)
            .unwrap();
        copy(&facts, &mut warned);
        let length = fs::metadata(&log).unwrap().len();
        let mut discovered = false;
        for _ in 0..64 {
            evidence
                .refresh_catalog(
                    &mut crate::viewer::lock(&evidence.storage.work),
                    crate::model::now_ms(),
                )
                .unwrap();
            discovered = crate::source_projection_ready(&options, "codex", selected)
                .unwrap()
                .is_some_and(|ready| ready.source.offset == length);
            if discovered {
                break;
            }
        }
        assert!(
            discovered,
            "reference Raw append lost ordinary metadata discovery"
        );

        // Start both publishers with the same stale observation and a changed
        // copy. Their exclusive facts lock serializes publication.
        facts.hostname = " invalid hostname ".into();
        crate::write_facts(&incoming_facts, &facts).unwrap();
        let last_seen = SystemTime::now() - STALE_AFTER - Duration::from_secs(10);
        fs::File::open(&incoming_facts)
            .unwrap()
            .set_modified(last_seen)
            .unwrap();
        let listing = receiver.scan(&mut warned).unwrap();
        let seen = listing[&metadata.directory].as_ref().unwrap();
        assert!(seen.stale);
        let sources =
            crate::SessionSources::with_machines(vec![(metadata.id.clone(), options.clone())]);
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                barrier.wait();
                receiver.copy_facts(&metadata.directory, seen, &[], &mut warned, &sources);
            });
            barrier.wait();
            analytics.sync_analytics_facts().unwrap();
        });
        let mut expected = facts.offline(modified_ms(&incoming_facts));
        expected.hostname = metadata.directory.clone();
        assert_eq!(read_facts(facts_path).unwrap(), expected);

        // The materializer retains its source across batches. A later push
        // and Viewer publication must survive syncing that same source again.
        facts.hostname = "new-host".into();
        facts.proc_starts.insert(42, 102);
        crate::write_facts(&incoming_facts, &facts).unwrap();
        let listing = receiver.scan(&mut warned).unwrap();
        let seen = listing[&metadata.directory].as_ref().unwrap();
        receiver.copy_facts(&metadata.directory, seen, &[], &mut warned, &sources);
        assert_eq!(read_facts(facts_path).unwrap(), facts);
        analytics.sync_analytics_facts().unwrap();
        assert_eq!(read_facts(facts_path).unwrap(), facts);

        crate::write_facts(
            &incoming_facts,
            &Facts {
                version: FACTS_VERSION + 1,
                ..facts.clone()
            },
        )
        .unwrap();
        analytics.sync_analytics_facts().unwrap();
        assert_eq!(read_facts(facts_path).unwrap(), facts);
        fs::remove_file(incoming_facts).unwrap();
        analytics.sync_analytics_facts().unwrap();
        assert_eq!(read_facts(facts_path).unwrap(), facts);
        fs::remove_dir_all(root).unwrap();
    }
}
