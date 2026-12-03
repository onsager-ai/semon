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
//! What the reader keeps of its own (each machine's metadata cache, and the
//! facts it serves) goes beside the `--cache` file, under
//! `received/<DIR's hash>/<machine-ID>/`. A machine's facts are copied there,
//! checked: a `facts.json` that is missing, not a regular file or unreadable
//! gives an offline machine named after its directory, with a warning, and
//! so does a hostname that can't name a machine. Facts not rewritten for
//! [`STALE_AFTER`] make the machine offline since they were written.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{FACTS_VERSION, Facts, Options, model::fnv};

/// The largest `facts.json` read. A larger one reads as unreadable.
const FACTS_MAX: u64 = 16 * 1024 * 1024;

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
    facts: Facts,
}

impl ReceivedAnalyticsSource {
    /// Publish the recorded inputs to the derived index's private facts path.
    /// Call while holding the analytics writer lock for this cache.
    pub fn sync_analytics_facts(&self) -> io::Result<()> {
        let path = self
            .options
            .facts
            .as_deref()
            .expect("received analytics facts path");
        if read_facts(path).is_ok_and(|old| old == self.facts) {
            return Ok(());
        }
        crate::write_facts(path, &self.facts)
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
        let identity = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        let state = options
            .cache
            .parent()
            .unwrap_or(Path::new("."))
            .join("received")
            .join(format!("{:016x}", fnv(&identity.to_string_lossy())));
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

    /// Resolve native homes and snapshot facts without publishing a reader copy.
    pub fn analytics_sources(&self, indexes: &Path) -> io::Result<Vec<ReceivedAnalyticsSource>> {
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
        let mut sources = Vec::new();
        for (name, seen) in self.scan(&mut BTreeSet::new())? {
            let Some(seen) = seen else { continue };
            let root = self.dir.join("machines").join(&name);
            let facts = if matches!(seen.facts, FactsSeen::File(..)) {
                read_facts(&root.join("facts.json"))
                    .ok()
                    .filter(|facts| facts.version == FACTS_VERSION)
            } else {
                None
            };
            let hostname = facts
                .as_ref()
                .map(|facts| facts.hostname.trim())
                .filter(|name| is_hostname(name))
                .map(str::to_owned);
            let options = self.options_at(&name, &seen, &indexes.join(&seen.machine.id));
            let observed = facts.unwrap_or_default();
            let origin_identity = semon_asi::store::MachineIdentity::new(
                observed.analytics_namespace.as_deref(),
                observed.host_id.as_deref(),
            )
            .map(|identity| identity.received(seen.machine.id.clone()));
            // Keep only the recorded inputs used by native warehouse admission
            // and projection. Runtime data stays with the receiver.
            let facts = Facts {
                version: FACTS_VERSION,
                hostname: hostname.clone().unwrap_or_else(|| seen.machine.id.clone()),
                codex_rollouts: observed.codex_rollouts,
                codex_provisional_rollouts: observed.codex_provisional_rollouts,
                repo_ids: observed.repo_ids,
                ..Facts::default()
            };
            sources.push(ReceivedAnalyticsSource {
                id: seen.machine.id,
                owner_name: seen.machine.owner_name,
                hostname,
                origin_identity,
                options,
                facts,
            });
        }
        Ok(sources)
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
        self.options_at(name, seen, &self.state.join(&seen.machine.id))
    }

    fn options_at(&self, name: &str, seen: &Seen, state: &Path) -> Options {
        let root = self.dir.join("machines").join(name);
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
            cache: state.join("sessions-index.json"),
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
        let mut warn = |kind: &str, now: bool, message: &dyn Fn() -> String| {
            let key = format!("{kind}:{name}");
            if !now {
                warned.remove(&key);
            } else if warned.insert(key) {
                eprintln!("semon: received machine {name}: {}", message());
            }
        };
        let root = self.dir.join("machines").join(name);
        let read = match seen.facts {
            FactsSeen::Missing => Err("it has no facts.json".to_owned()),
            FactsSeen::NotFile => Err("its facts.json is not a regular file".to_owned()),
            FactsSeen::File(..) => read_facts(&root.join("facts.json"))
                .map_err(|error| format!("its facts.json can't be read ({error})")),
        };
        warn("facts", read.is_err(), &|| {
            format!(
                "{}; it is shown as offline, with nothing running",
                read.as_ref().err().cloned().unwrap_or_default()
            )
        });
        let facts = match read {
            Ok(mut facts) => {
                let hostname = facts.hostname.trim().to_owned();
                let valid = is_hostname(&hostname);
                warn("hostname", !valid, &|| {
                    format!("its hostname {hostname:?} can't name a machine; it is shown as {name}")
                });
                facts.hostname = if valid { hostname } else { name.to_owned() };
                warn("local", hosts.contains(&facts.hostname), &|| {
                    format!(
                        "it has this machine's hostname, {}; it is served as a separate machine \
                         (--no-local leaves this one out)",
                        facts.hostname
                    )
                });
                let stale = seen.stale && facts.offline_since.is_none();
                warn("stale", stale, &|| {
                    format!(
                        "its facts are over {} seconds old; it is shown as offline since they \
                         were written",
                        STALE_AFTER.as_secs()
                    )
                });
                if stale {
                    facts = facts.offline(modified_ms(&root.join("facts.json")));
                }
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
        // A heartbeat refreshes the receiver's liveness stamp, but identical
        // normalized facts must not rewrite this copy and rebuild every model.
        if read_facts(&copy).is_ok_and(|previous| previous == facts) {
            return;
        }
        // This reader-owned copy is a producer input, unlike the receiver's
        // incoming facts. follow() holds its discovery mutex; producers never
        // acquire that mutex. Serialize publication under the same facts fence
        // as hosted receivers, and retain dirty work if publication fails.
        let publish = || -> io::Result<()> {
            let owner = sources.custody_source(&seen.machine.id)?;
            if !owner.storage.is_postgres() && crate::index_rebuild::needed(&owner.options)? {
                // A rebuilt Index has no previous Facts dependency to invalidate.
                // Fence this independently authorized reader copy against replay.
                let _lock =
                    crate::source_change::SourceLock::acquire(&owner.options, "facts", true)?;
                if crate::index_rebuild::needed(&owner.options)? {
                    return crate::write_facts(&copy, &facts);
                }
            }
            let intent =
                crate::SessionFactsWrite::begin_observed_in(sources, &seen.machine.id, &facts)?;
            crate::write_facts(&copy, &facts)?;
            intent.complete()
        };
        if let Err(error) = publish() {
            eprintln!("semon: received machine {name}: can't keep its facts: {error}");
        }
    }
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
    let mut attempts = 0;
    let bytes = loop {
        attempts += 1;
        match crate::read_regular_at_most(path, FACTS_MAX) {
            Err(error) if error.kind() == io::ErrorKind::InvalidInput && attempts < 3 => {}
            read => break read?,
        }
    };
    serde_json::from_slice(&bytes)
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
            let path = options.cache.with_extension("sqlite3");
            if !path.exists() {
                return 0_i64;
            }
            rusqlite::Connection::open(path)
                .unwrap()
                .query_row(
                    "SELECT COALESCE((SELECT CAST(value AS INTEGER) FROM meta WHERE key='catalog_source_revision'),0)",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap()
        };
        let before = revision();
        facts.codex_locks.insert("selected".into(), 42);
        facts.proc_starts.insert(42, 100);
        copy(&facts, &mut warned);
        let changed = revision();
        assert!(
            changed > before,
            "received runtime bypassed durable facts invalidation"
        );
        let facts_path = options.facts.as_ref().unwrap();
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
        fs::remove_dir_all(root).unwrap();
    }
}
