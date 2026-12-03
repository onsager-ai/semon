//! What the model takes from the machine rather than from the log files:
//! the hostname, the home directory, which processes are alive, which Codex
//! runs hold their writer lock, and the repository of each working
//! directory. [`local_facts`] reads them here; [`Options::facts`] makes the
//! builder take them from a file instead, so a copy of the log files built
//! elsewhere gives the same model as the original.

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{self, Read},
    path::Path,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Options, events::EventCache, lock_pid, model, proc_start};

mod native_names;
pub(crate) mod source_authority;
pub use native_names::NativeName;

pub const FACTS_VERSION: u32 = 2;

/// The environment variables Semon reads from a session's process, by exact
/// name: Ostrom's run contract (its `docs/loops.md`, "The run environment is
/// a contract"). Every other entry of the environment is dropped as it is
/// parsed, never kept, logged or compared beyond its name.
pub const RUN_VARIABLES: [&str; 3] = ["OSTROM_RUN_ID", "OSTROM_WORK_ORDER_ID", "SEMON_PARENT"];

/// The most of `/proc/<pid>/environ` that is read. A larger environment
/// isn't read at all: a cut one could hold a cut value.
const ENVIRON_MAX: u64 = 256 * 1024;

/// The machine's side of a model, as JSON.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Facts {
    pub version: u32,
    /// Paired sender observation fence on a full pushed facts commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_observation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_sequence: Option<u64>,
    /// What the model names the machine by.
    #[serde(default)]
    pub hostname: String,
    /// Existing sender-local analytics namespace, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analytics_namespace: Option<String>,
    /// Domain-separated hash of the OS machine ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_id: Option<String>,
    /// `$HOME`, which paths in tool summaries are shortened against.
    pub home: Option<String>,
    /// The start time (`/proc/<pid>/stat` field 22) of each process a Claude
    /// `sessions/<pid>.json` names, when that process exists. A pid file is
    /// live when its `procStart` equals this.
    pub proc_starts: BTreeMap<u32, u64>,
    /// Claude PID files whose processes were observed absent. A pid missing
    /// from both process observations has unknown liveness.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub missing_claude_pids: BTreeSet<u32>,
    /// Current native Codex plain-rollout paths, relative to its home.
    /// None is an older snapshot with unknown source selection; Some(empty)
    /// explicitly selects no sources. Retired mirrored bytes stay retained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_rollouts: Option<BTreeSet<String>>,
    /// Receiver-proven provisional prefixes, served as a separate overlay.
    /// Local collectors never populate this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_provisional_rollouts: Option<BTreeSet<String>>,
    /// Each Codex thread whose writer lock is held, with the holder's pid.
    pub codex_locks: BTreeMap<String, u32>,
    /// The repository (its directory's name) of every working directory the
    /// logs name, or null when it's in none.
    pub repos: BTreeMap<String, Option<String>>,
    /// The sanitized `origin` identity (`repo_id`) of every working directory
    /// in a repository.
    pub repo_ids: BTreeMap<String, RepoId>,
    /// Set by a receiver that has stopped hearing from the machine: when it
    /// was last seen (epoch ms). The machine then counts as offline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_since: Option<i64>,
    /// Each live session process's run ids ([`RUN_VARIABLES`] only), by
    /// pid: empty when its environment holds none. A pid is missing when
    /// its environment couldn't be read whole.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub runs: BTreeMap<u32, BTreeMap<String, String>>,
    /// Parent pid chains observed for live known session processes, nearest first.
    /// Optional in v2 facts, so existing receivers remain compatible.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub process_ancestors: BTreeMap<u32, Vec<u32>>,
    /// Extracted run snapshots from the sibling Claude state file. The
    /// reader retains only the session/run fields and model usage allowlist.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reported_runs: Vec<ReportedRunSnapshot>,
    /// Name-only observations, qualified by this machine's source and native harness/id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub native_names: Vec<NativeName>,
    /// Typed card snapshot included only in opted-in full pushes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stream_cards: Vec<crate::body_query::StreamCard>,
}

/// Repository origin, with local remotes explicitly classified as paths.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum RepoId {
    /// `host[:port]/owner/repo`, without credentials, scheme or `.git`.
    Remote(String),
    /// A `file:` or local-path remote, as written.
    Path(String),
    /// A repository with no usable `origin`.
    Unknown,
}

/// The allowlisted values of one `projects.*` last-run record. The project
/// path is intentionally not retained. `captureAt` is generated locally so
/// a later comparison can stop at the exact snapshot boundary.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportedRunSnapshot {
    pub last_session_id: String,
    pub last_start_time: i64,
    pub last_cost: Option<f64>,
    pub last_duration: Option<u64>,
    pub last_api_duration: Option<u64>,
    pub last_tool_duration: Option<u64>,
    pub last_lines_added: Option<u64>,
    pub last_lines_removed: Option<u64>,
    #[serde(default)]
    pub last_model_usage: BTreeMap<String, ReportedModelUsage>,
    pub capture_at: i64,
}

/// The explicitly allowed fields within one `lastModelUsage` value.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ReportedModelUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub thinking_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub web_search_requests: u64,
    pub cost_usd: Option<f64>,
}

impl Facts {
    /// The same machine, offline since `last_seen` (epoch ms): its hostname,
    /// home and repositories, and no live process or held lock.
    pub fn offline(&self, last_seen: i64) -> Self {
        Self {
            proc_starts: BTreeMap::new(),
            missing_claude_pids: BTreeSet::new(),
            codex_locks: BTreeMap::new(),
            runs: BTreeMap::new(),
            offline_since: Some(last_seen),
            native_names: self
                .native_names
                .iter()
                .cloned()
                .map(|mut name| {
                    name.freshness = "stale".into();
                    name
                })
                .collect(),
            ..self.clone()
        }
    }
}

/// Observe machine identity without opening or creating an analytics index.
pub fn local_analytics_identity(options: &Options) -> semon_asi::store::OriginIdentity {
    semon_asi::store::OriginIdentity {
        enrollment_id: None,
        analytics_namespace: options
            .cache
            .parent()
            .and_then(|state| crate::analytics_namespace::read_file(state).ok().flatten())
            .map(|identity| identity.namespace),
        host_id: host_id(),
    }
}

fn host_id() -> Option<String> {
    let mut hash = Sha256::new();
    hash.update(b"semon:analytics:host-id:v1\0");
    hash.update(read_machine_id()?);
    Some(format!("host-id:{:x}", hash.finalize()))
}

fn read_machine_id() -> Option<String> {
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(path) = env::var_os("SEMON_HOST_ID_PATH") {
        return fs::read_to_string(path)
            .ok()
            .and_then(|value| normalize_machine_id(&value));
    }
    os_machine_id()
}

#[cfg(any(test, feature = "test-hooks", target_os = "linux", target_os = "macos"))]
fn normalize_machine_id(value: &str) -> Option<String> {
    let hex = value.trim().replace('-', "").to_ascii_lowercase();
    (hex.len() == 32
        && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
        && hex.bytes().any(|byte| byte != b'0'))
    .then_some(hex)
}

#[cfg(target_os = "linux")]
fn os_machine_id() -> Option<String> {
    ["/etc/machine-id", "/var/lib/dbus/machine-id"]
        .into_iter()
        .find_map(|path| {
            fs::read_to_string(path)
                .ok()
                .and_then(|id| normalize_machine_id(&id))
        })
}

#[cfg(target_os = "macos")]
fn os_machine_id() -> Option<String> {
    let output = std::process::Command::new("/usr/sbin/ioreg")
        .args(["-rd1", "-c", "IOPlatformExpertDevice"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    std::str::from_utf8(&output.stdout)
        .ok()?
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key.trim() == "\"IOPlatformUUID\"")
                .then(|| normalize_machine_id(value.trim().trim_matches('"')))
                .flatten()
        })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn os_machine_id() -> Option<String> {
    None
}

/// Reads this machine's facts for the homes `options` names. The working
/// directories come from the shared native metadata scan and reusable Event
/// Index; repositories are
/// found by walking up from each one to a `.git` (a linked worktree resolves
/// to the repository it was made from).
pub fn local_facts(options: &Options, source_key: &str) -> io::Result<Facts> {
    let mut source = FactsSource::new(options, source_key);
    let facts = source.facts()?;
    source.flush()?;
    Ok(facts)
}

/// Collect local Facts through an admitted runtime backend.
pub fn local_facts_in(sources: &crate::SessionSources, source_key: &str) -> io::Result<Facts> {
    FactsSource::new_in(sources, source_key)?.facts()
}

/// Computes local facts while keeping the event index open between calls.
/// The index commits each file's change as it reads it.
pub struct FactsSource {
    options: crate::Options,
    source_key: String,
    cache: Option<EventCache>,
    dirty: bool,
    owner: Option<std::sync::Arc<crate::native_evidence::NativeEvidence>>,
}

impl FactsSource {
    /// Collect using the admitted runtime owner, including its PostgreSQL index
    /// and durable reported usage. This opens no SQLite store in PostgreSQL mode.
    pub fn new_in(sources: &crate::SessionSources, source_key: &str) -> io::Result<Self> {
        let owner = sources.custody_source(source_key)?;
        if owner.storage.is_postgres() {
            return Ok(Self {
                options: owner.options.clone(),
                source_key: source_key.to_owned(),
                cache: None,
                dirty: false,
                owner: Some(owner),
            });
        }
        Ok(Self::new(&owner.options, source_key))
    }

    /// Keeps the event Index open after the first successful collection.
    pub fn new(options: &crate::Options, source_key: &str) -> Self {
        Self {
            options: options.clone(),
            source_key: source_key.to_owned(),
            cache: None,
            dirty: false,
            owner: None,
        }
    }

    /// Reads this machine's current facts, using the in-memory event cache.
    pub fn facts(&mut self) -> io::Result<Facts> {
        if let Some(owner) = &self.owner {
            #[cfg(feature = "postgres")]
            return owner.storage.local_facts();
            #[cfg(not(feature = "postgres"))]
            {
                let _ = owner;
                return Err(io::Error::other("PostgreSQL feature required"));
            }
        }
        if self.cache.is_none() {
            let namespace =
                crate::storage::Namespace::new(&self.source_key).map_err(io::Error::other)?;
            let cache = if self.options.index_recovery.allowed() {
                crate::storage::sqlite::open_index(&self.options, &namespace)
                    .map_err(io::Error::other)?
            } else {
                let mut cache = EventCache::open(&self.options.cache).map_err(io::Error::other)?;
                crate::storage::sqlite::bind(&mut cache, &namespace).map_err(io::Error::other)?;
                cache
            };
            self.cache = Some(cache);
        }
        let cache = self.cache.as_mut().expect("opened facts Index");
        cache.refresh_reported_runs(&self.options.claude_json, model::now_ms(), &mut self.dirty);
        collect_facts(&self.options, cache, &mut self.dirty)
    }

    /// Nothing is left to save: the event index commits each file's change
    /// as it reads it. Kept so callers that flush at the end still build.
    pub fn flush(&mut self) -> io::Result<()> {
        self.dirty = false;
        Ok(())
    }
}

pub(crate) fn collect_facts(
    options: &crate::Options,
    cache: &mut EventCache,
    dirty: &mut bool,
) -> io::Result<Facts> {
    let cwds = model::working_dirs(options, cache, dirty)?;
    let repo_ids = cwds
        .iter()
        .filter_map(|cwd| {
            crate::repo::repo_id(cwd, env_home().as_deref().map(Path::new))
                .map(|id| (cwd.clone(), id))
        })
        .collect();
    let repos = cwds
        .into_iter()
        .map(|cwd| {
            let repo = model::repo_of(&cwd, env_home().as_deref().map(Path::new));
            (cwd, repo)
        })
        .collect();
    let mut facts = local_runtime_facts(options)?;
    let identity = local_analytics_identity(options);
    facts.analytics_namespace = identity.analytics_namespace;
    facts.host_id = identity.host_id;
    facts.repos = repos;
    facts.repo_ids = repo_ids;
    facts.codex_rollouts = Some(
        crate::inputs(options)?
            .into_iter()
            .filter(|input| input.root == crate::InputRoot::Codex)
            .map(|input| input.path)
            .collect(),
    );
    facts.reported_runs = cache.reported_runs().cloned().collect();
    facts.native_names = native_names::read(&options.codex_home);
    Ok(facts)
}

/// Fresh allowlisted process/lock/run observations, without transcript, event
/// index or repository scans. Source inventory is deliberately unknown.
pub fn local_runtime_facts(options: &crate::Options) -> io::Result<Facts> {
    Ok(local_runtime_facts_with_locks(options).0)
}

pub(crate) fn local_runtime_facts_with_locks(options: &Options) -> (Facts, bool) {
    let observations = claude_pids(options)
        .into_iter()
        .filter_map(|pid| observe_claude_proc(options, pid).map(|start| (pid, start)))
        .collect();
    let locks = codex_lock_observations(options);
    let locks_known = locks.is_some();
    let codex_locks = locks.map_or_else(BTreeMap::new, |(_, held)| held);
    let pids = model::pid_files(options, &MachineFacts::Local);
    (
        local_process_facts(options, &pids, observations, codex_locks),
        locks_known,
    )
}

fn observe_claude_proc(options: &Options, pid: u32) -> Option<Option<u64>> {
    crate::observe_claude_proc_start(&options.proc_root, pid)
}

fn local_process_facts(
    options: &Options,
    pids: &[model::PidFile],
    observations: BTreeMap<u32, Option<u64>>,
    codex_locks: BTreeMap<String, u32>,
) -> Facts {
    let mut proc_starts = BTreeMap::new();
    let mut missing_claude_pids = BTreeSet::new();
    for (pid, start) in observations {
        if let Some(start) = start {
            proc_starts.insert(pid, start);
        } else {
            missing_claude_pids.insert(pid);
        }
    }
    let mut runs = BTreeMap::new();
    let mut process_ancestors = BTreeMap::new();
    let machine = MachineFacts::Local;
    let processes = pids
        .iter()
        .filter(|pid| pid.alive)
        .map(|pid| (pid.pid, pid.start))
        .chain(
            codex_locks
                .values()
                .map(|&pid| (pid, proc_starts.get(&pid).copied())),
        );
    for (pid, start) in processes {
        if let Some(run) = machine.run(options, pid, start) {
            runs.insert(pid, run);
        }
        if let Some(ancestors) = machine.ancestors(options, pid)
            && start.is_none_or(|start| machine.proc_start(options, pid) == Some(start))
        {
            process_ancestors.insert(pid, ancestors);
        }
    }
    Facts {
        process_ancestors,
        version: FACTS_VERSION,
        push_observation_id: None,
        push_sequence: None,
        hostname: model::local_hostname(options),
        analytics_namespace: None,
        host_id: None,
        home: env_home(),
        proc_starts,
        missing_claude_pids,
        codex_locks,
        codex_rollouts: None,
        codex_provisional_rollouts: None,
        repos: BTreeMap::new(),
        repo_ids: BTreeMap::new(),
        offline_since: None,
        runs,
        reported_runs: Vec::new(),
        native_names: Vec::new(),
        stream_cards: Vec::new(),
    }
}

pub(crate) fn env_home() -> Option<String> {
    env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(|home| home.to_string_lossy().into_owned())
}

/// The pids of `claude/sessions/<pid>.json`. Only those names: `*.key`
/// files are never opened.
fn claude_pids(options: &Options) -> BTreeSet<u32> {
    let Ok(entries) = fs::read_dir(options.claude_home.join("sessions")) else {
        return BTreeSet::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let pid = name.to_str()?.strip_suffix(".json")?;
            (!pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| pid.parse().ok())
                .flatten()
        })
        .collect()
}

fn codex_locks(options: &Options) -> BTreeMap<String, u32> {
    codex_lock_observations(options).map_or_else(BTreeMap::new, |(_, held)| held)
}

fn codex_lock_observations(options: &Options) -> Option<(BTreeSet<String>, BTreeMap<String, u32>)> {
    let locks = fs::read_to_string(options.proc_root.join("locks")).ok()?;
    let mut files = BTreeSet::new();
    let mut held = BTreeMap::new();
    if let Ok(entries) = fs::read_dir(options.codex_home.join("thread-writer-locks")) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(|name| name.strip_suffix(".lock")) else {
                continue;
            };
            if entry.metadata().is_ok_and(|metadata| metadata.is_file()) {
                files.insert(id.to_owned());
            }
            #[cfg(unix)]
            if let Ok((major, minor, ino)) = crate::lock_identity(&entry.path())
                && let Some(pid) = lock_pid(&locks, major, minor, ino)
            {
                held.insert(id.to_owned(), pid);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = locks;
    Some((files, held))
}

/// Order name observations across Index writers using the wall clock, even
/// when presentation tests fix the model's clock.
pub(crate) fn native_name_capture_time() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| {
            i64::try_from(time.as_micros()).unwrap_or(i64::MAX)
        })
}

/// One in-memory capture for the complete local materialization refresh.
/// A subsequent refresh captures again, including in watch mode.
pub(crate) struct LocalRuntime {
    pub(crate) facts: Facts,
    pub(crate) pids: Vec<model::PidFile>,
    lock_files: Option<BTreeSet<String>>,
    pub(crate) native_names_captured_at: i64,
    pub(crate) reported_runs_stamp: Option<crate::events::ReportedFileStamp>,
    pub(crate) captured_at: i64,
    pub(crate) generation: String,
}

impl LocalRuntime {
    pub(crate) fn codex_locks_known(&self) -> bool {
        self.lock_files.is_some()
    }

    pub(crate) fn capture(options: &Options) -> io::Result<Self> {
        use sha2::{Digest, Sha256};

        let captured_at = model::now_ms();
        let mut pids = model::pid_files(options, &MachineFacts::Local);
        let locks = codex_lock_observations(options);
        let (lock_files, held_locks) = match locks {
            Some((files, held)) => (Some(files), held),
            None => (None, BTreeMap::new()),
        };
        let mut observations = pids
            .iter()
            .filter_map(|pid| observe_claude_proc(options, pid.pid).map(|start| (pid.pid, start)))
            .collect::<BTreeMap<_, _>>();
        for pid in &mut pids {
            pid.alive &= observations.get(&pid.pid).copied().flatten() == pid.start;
        }
        for &pid in held_locks.values() {
            if let Some(start) = proc_start(&options.proc_root, pid) {
                observations.insert(pid, Some(start));
            }
        }
        let mut facts = local_process_facts(options, &pids, observations, held_locks);
        facts
            .missing_claude_pids
            .retain(|&pid| observe_claude_proc(options, pid) == Some(None));
        // Exclude sessions that changed process identity during the capture.
        facts
            .proc_starts
            .retain(|&pid, start| proc_start(&options.proc_root, pid) == Some(*start));
        if !facts.codex_locks.is_empty() {
            let current = codex_locks(options);
            facts.codex_locks.retain(|id, pid| {
                current.get(id) == Some(pid) && facts.proc_starts.contains_key(pid)
            });
        }
        facts
            .runs
            .retain(|pid, _| facts.proc_starts.contains_key(pid));
        facts
            .process_ancestors
            .retain(|pid, _| facts.proc_starts.contains_key(pid));
        for pid in &mut pids {
            let observed = recorded_claude_proc(&facts, pid.pid);
            let alive = pid
                .start
                .zip(observed)
                .map(|(start, observed)| Some(start) == observed);
            pid.alive &= alive == Some(true);
            pid.gone &= alive == Some(false);
        }
        let native_names_captured_at = native_name_capture_time();
        facts.native_names = native_names::read(&options.codex_home);
        for name in &mut facts.native_names {
            name.observed_at = 0;
        }
        let reported_runs_stamp =
            crate::events::capture_reported_runs(&options.claude_json).map(|(stamp, runs)| {
                facts.reported_runs = runs;
                stamp
            });
        let bytes = serde_json::to_vec(&(&facts, &pids, &lock_files)).map_err(io::Error::other)?;
        let generation = format!("{:x}", Sha256::digest(bytes));
        Ok(Self {
            facts,
            pids,
            lock_files,
            native_names_captured_at,
            reported_runs_stamp,
            captured_at,
            generation,
        })
    }
}

/// Where the builder learns about the machine: this one, or a facts file.
pub(crate) enum MachineFacts {
    Local,
    Captured(Arc<LocalRuntime>),
    Recorded(Box<Facts>),
}

/// A Codex writer lock's state, as the V1 tree reports it.
pub(crate) enum Lock {
    Held(u32),
    Free,
    Unknown,
}

fn recorded_claude_proc(facts: &Facts, pid: u32) -> Option<Option<u64>> {
    if facts.offline_since.is_some()
        || (facts.proc_starts.contains_key(&pid) && facts.missing_claude_pids.contains(&pid))
    {
        return None;
    }
    facts
        .proc_starts
        .get(&pid)
        .copied()
        .map(Some)
        .or_else(|| facts.missing_claude_pids.contains(&pid).then_some(None))
}

impl MachineFacts {
    pub(crate) fn local_capture(&self) -> Option<&LocalRuntime> {
        match self {
            Self::Captured(runtime) => Some(runtime),
            _ => None,
        }
    }

    /// Presentation reads must not repair the facts source-authority projection.
    pub(crate) fn native_names_read_only(options: &Options) -> io::Result<Vec<NativeName>> {
        match &options.facts {
            None => Ok(native_names::read(&options.codex_home)),
            Some(path) => {
                let file = fs::File::open(path)?;
                let facts: Facts = serde_json::from_reader(io::BufReader::new(file))
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
                Ok(facts
                    .native_names
                    .into_iter()
                    .filter(NativeName::valid)
                    .take(4096)
                    .collect())
            }
        }
    }

    pub(crate) fn native_names(&self, options: &Options) -> Vec<NativeName> {
        match self {
            Self::Local => native_names::read(&options.codex_home),
            Self::Captured(runtime) => runtime.facts.native_names.clone(),
            Self::Recorded(facts) => facts
                .native_names
                .iter()
                .filter(|name| name.valid())
                .take(4096)
                .cloned()
                .collect(),
        }
    }

    /// A facts file that is missing or unreadable reads as a machine with
    /// nothing running and nothing known.
    pub(crate) fn of(options: &Options) -> Self {
        match &options.facts {
            None => Self::Local,
            Some(path) => Self::Recorded(Box::new(read_facts(path).unwrap_or_default())),
        }
    }

    /// Current-source selection is collector evidence, never a guessed move.
    pub(crate) fn codex_rollout_is_current(&self, options: &Options, path: &Path) -> bool {
        let Self::Recorded(facts) = self else {
            return true;
        };
        if facts.codex_rollouts.is_none() && facts.codex_provisional_rollouts.is_none() {
            return true;
        };
        let Ok(relative) = path.strip_prefix(&options.codex_home) else {
            return false;
        };
        let relative = relative
            .components()
            .map(|part| part.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        crate::is_input_path("codex", &relative)
            && (facts
                .codex_rollouts
                .as_ref()
                .is_some_and(|paths| paths.contains(&relative))
                || facts
                    .codex_provisional_rollouts
                    .as_ref()
                    .is_some_and(|paths| paths.contains(&relative)))
    }

    pub(crate) fn claude_proc_start(&self, options: &Options, pid: u32) -> Option<Option<u64>> {
        match self {
            Self::Local => observe_claude_proc(options, pid),
            Self::Captured(runtime) => recorded_claude_proc(&runtime.facts, pid),
            Self::Recorded(facts) => recorded_claude_proc(facts, pid),
        }
    }

    pub(crate) fn proc_start(&self, options: &Options, pid: u32) -> Option<u64> {
        match self {
            Self::Local => proc_start(&options.proc_root, pid),
            Self::Captured(runtime) => runtime.facts.proc_starts.get(&pid).copied(),
            Self::Recorded(facts) => facts.proc_starts.get(&pid).copied(),
        }
    }

    pub(crate) fn hostname(&self, options: &Options) -> String {
        match self {
            Self::Local => model::local_hostname(options),
            Self::Captured(runtime) => runtime.facts.hostname.clone(),
            Self::Recorded(facts) if facts.hostname.trim().is_empty() => "localhost".into(),
            Self::Recorded(facts) => facts.hostname.trim().to_owned(),
        }
    }

    pub(crate) fn home(&self) -> Option<String> {
        match self {
            Self::Local => env_home(),
            Self::Captured(runtime) => runtime.facts.home.clone(),
            Self::Recorded(facts) => facts.home.clone(),
        }
    }

    /// `None` when the repository comes from walking the local disk.
    pub(crate) fn recorded_repo(&self, cwd: &str) -> Option<Option<String>> {
        match self {
            Self::Local | Self::Captured(_) => None,
            Self::Recorded(facts) => Some(facts.repos.get(cwd).cloned().flatten()),
        }
    }

    /// `None` when the origin identity comes from walking the local disk.
    pub(crate) fn recorded_repo_id(&self, cwd: &str) -> Option<Option<RepoId>> {
        match self {
            Self::Local | Self::Captured(_) => None,
            Self::Recorded(facts) => Some(facts.repo_ids.get(cwd).cloned()),
        }
    }

    /// Codex threads whose writer lock is held, with the holder's pid.
    /// `None` when this machine's `/proc/locks` can't be read: then nothing
    /// is known about any lock.
    pub(crate) fn codex_lock_pids(&self, options: &Options) -> Option<BTreeMap<String, u32>> {
        match self {
            Self::Local => fs::metadata(options.proc_root.join("locks"))
                .is_ok()
                .then(|| codex_locks(options)),
            Self::Captured(runtime) => runtime
                .lock_files
                .as_ref()
                .map(|_| runtime.facts.codex_locks.clone()),
            Self::Recorded(facts) => Some(facts.codex_locks.clone()),
        }
    }

    pub(crate) fn ancestors(&self, options: &Options, pid: u32) -> Option<Vec<u32>> {
        match self {
            Self::Captured(runtime) => runtime.facts.process_ancestors.get(&pid).cloned(),
            Self::Recorded(facts) => facts.process_ancestors.get(&pid).cloned(),
            Self::Local => {
                let initial = proc_start(&options.proc_root, pid)?;
                let mut ancestors = Vec::new();
                let mut seen = BTreeSet::new();
                let mut current = pid;
                // A bounded /proc walk, no environ or command line reads here.
                while ancestors.len() < 64 && seen.insert(current) {
                    let text = fs::read_to_string(
                        options.proc_root.join(current.to_string()).join("stat"),
                    )
                    .ok()?;
                    let tail = text.rsplit_once(')')?.1;
                    let parent = tail.split_whitespace().nth(1)?.parse::<u32>().ok()?;
                    if parent == 0 {
                        break;
                    }
                    ancestors.push(parent);
                    current = parent;
                }
                (proc_start(&options.proc_root, pid) == Some(initial)).then_some(ancestors)
            }
        }
    }

    /// A live process's run ids. On this machine they are read from
    /// `/proc/<pid>/environ`; when `start` is given, the process must still
    /// have that start time after the read, or it isn't the one the record
    /// names. Recorded facts give what the machine recorded.
    pub(crate) fn run(
        &self,
        options: &Options,
        pid: u32,
        start: Option<u64>,
    ) -> Option<BTreeMap<String, String>> {
        match self {
            Self::Local => {
                let run = read_run(&options.proc_root, pid)?;
                start
                    .is_none_or(|start| proc_start(&options.proc_root, pid) == Some(start))
                    .then_some(run)
            }
            Self::Captured(runtime) => runtime.facts.runs.get(&pid).cloned(),
            Self::Recorded(facts) => facts.runs.get(&pid).cloned(),
        }
    }

    /// Whether a Codex thread has a writer-lock file. `None` for recorded
    /// facts, which name only the held locks.
    pub(crate) fn codex_lock_file(&self, options: &Options, id: &str) -> Option<bool> {
        match self {
            // An id is a file name, never a path.
            Self::Local => Some(
                !id.is_empty()
                    && !id.starts_with('.')
                    && !id.contains(['/', '\\'])
                    && options
                        .codex_home
                        .join("thread-writer-locks")
                        .join(format!("{id}.lock"))
                        .is_file(),
            ),
            Self::Captured(runtime) => runtime.lock_files.as_ref().map(|files| files.contains(id)),
            Self::Recorded(_) => None,
        }
    }

    /// One Codex thread's writer lock, for the V1 tree.
    pub(crate) fn codex_lock(&self, options: &Options, locks: Option<&str>, id: &str) -> Lock {
        match self {
            Self::Recorded(facts) => match facts.codex_locks.get(id) {
                Some(pid) => Lock::Held(*pid),
                None => Lock::Free,
            },
            Self::Captured(runtime) => match runtime.facts.codex_locks.get(id) {
                Some(pid) => Lock::Held(*pid),
                None if runtime.lock_files.is_some() => Lock::Free,
                None => Lock::Unknown,
            },
            Self::Local => local_codex_lock(options, locks, id),
        }
    }
}

#[cfg(unix)]
fn local_codex_lock(options: &Options, locks: Option<&str>, id: &str) -> Lock {
    let Some(locks) = locks else {
        return Lock::Unknown;
    };
    match crate::lock_identity(
        &options
            .codex_home
            .join("thread-writer-locks")
            .join(format!("{id}.lock")),
    ) {
        Ok((major, minor, ino)) => match lock_pid(locks, major, minor, ino) {
            Some(pid) => Lock::Held(pid),
            None => Lock::Free,
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Lock::Free,
        Err(_) => Lock::Unknown,
    }
}

#[cfg(not(unix))]
fn local_codex_lock(_: &Options, _: Option<&str>, _: &str) -> Lock {
    Lock::Unknown
}

/// The run ids in `<proc_root>/<pid>/environ`. `None` when it can't be
/// read, is larger than [`ENVIRON_MAX`], or holds a run id that isn't UTF-8.
pub(crate) fn read_run(proc_root: &Path, pid: u32) -> Option<BTreeMap<String, String>> {
    let file = fs::File::open(proc_root.join(pid.to_string()).join("environ")).ok()?;
    // One buffer, big enough for the whole read: a growing one would leave
    // copies of the environment in freed memory that the wipe below never
    // reaches.
    let mut environ = Vec::with_capacity(ENVIRON_MAX as usize + 1);
    let read = file.take(ENVIRON_MAX + 1).read_to_end(&mut environ);
    let run = (read.is_ok() && environ.len() as u64 <= ENVIRON_MAX)
        .then(|| run_of(&environ))
        .flatten();
    wipe(&mut environ);
    run
}

/// Zeroes a buffer that held a process environment, so nothing else of it
/// outlives the parse in this process's memory. Volatile writes and a fence
/// keep the optimiser from dropping the stores as dead before the free.
/// Best-effort: the kernel's copy, and anything read before, are out of
/// reach.
fn wipe(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        // SAFETY: `byte` is a valid, aligned, exclusive reference to a u8.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// The [`RUN_VARIABLES`] entries of a NUL-separated environment, by exact
/// name; the first of a repeated name wins, as `getenv` has it. Every other
/// entry is skipped by its name alone.
fn run_of(environ: &[u8]) -> Option<BTreeMap<String, String>> {
    let mut run = BTreeMap::new();
    for entry in environ.split(|byte| *byte == 0) {
        let Some(equals) = entry.iter().position(|byte| *byte == b'=') else {
            continue;
        };
        let Some(name) = RUN_VARIABLES
            .into_iter()
            .find(|name| entry[..equals] == *name.as_bytes())
        else {
            continue;
        };
        if run.contains_key(name) {
            continue;
        }
        let value = std::str::from_utf8(&entry[equals + 1..]).ok()?;
        if name == "SEMON_PARENT" && crate::parent_links::parse(value).is_none() {
            continue;
        }
        run.insert(name.to_owned(), value.to_owned());
    }
    Some(run)
}

/// Reads a facts file written by [`write_facts`] (or received as JSON).
pub fn read_facts(path: &Path) -> io::Result<Facts> {
    let mut file = fs::File::open(path)?;
    let before = source_authority::Identity::of(&file.metadata()?).ok();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let facts = serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    // This legacy/full observation already reads all facts. It may repair a
    // missing derived index; focused reads never use it as a fallback.
    if let Some(identity) = before
        && source_authority::Identity::of(&file.metadata()?)
            .ok()
            .as_ref()
            == Some(&identity)
        && source_authority::CurrentSources::open(path).is_err()
    {
        let _ = source_authority::publish(path, &facts, &identity);
    }
    Ok(facts)
}

/// Writes facts as JSON, atomically.
pub fn write_facts(path: &Path, facts: &Facts) -> io::Result<()> {
    let file = crate::save_json_file(path, facts)?;
    if let Ok(metadata) = file.metadata()
        && let Ok(identity) = source_authority::Identity::of(&metadata)
    {
        // Facts remain the original record even if optional projection I/O
        // fails. Readers reject the old index's mismatched file identity.
        let _ = source_authority::publish(path, facts, &identity);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::atomic::{AtomicU64, Ordering},
        time::Duration,
    };

    static NEXT: AtomicU64 = AtomicU64::new(0);

    #[test]
    fn a_wipe_zeroes_every_byte() {
        let mut bytes = b"OSTROM_RUN_ID=r1\0SECRET=x".to_vec();
        wipe(&mut bytes);
        assert!(bytes.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn only_the_run_variables_are_kept_by_exact_name() {
        let run = run_of(
            b"A=1\0OSTROM_RUN_ID=r1\0OSTROM_RUN_ID=later\0ostrom_run_id=lower\0OSTROM_RUN_ID_X=no\0\
              =empty\0NOEQUALS\0OSTROM_WORK_ORDER_ID=\0SECRET=OSTROM_RUN_ID=x",
        )
        .unwrap();
        assert_eq!(
            run,
            BTreeMap::from([
                ("OSTROM_RUN_ID".to_owned(), "r1".to_owned()),
                ("OSTROM_WORK_ORDER_ID".to_owned(), String::new()),
            ])
        );
        assert_eq!(run_of(b"PATH=/bin\0"), Some(BTreeMap::new()));
        assert_eq!(run_of(b""), Some(BTreeMap::new()));
        assert_eq!(run_of(b"OSTROM_RUN_ID=\xff\0"), None);
        // A non-UTF-8 entry that isn't a run variable is only skipped.
        assert_eq!(
            run_of(b"BLOB=\xff\0OSTROM_RUN_ID=r2"),
            Some(BTreeMap::from([(
                "OSTROM_RUN_ID".to_owned(),
                "r2".to_owned()
            )]))
        );
    }

    #[test]
    fn facts_source_reads_the_event_cache_once_for_repeated_facts() {
        let root = env::temp_dir().join(format!(
            "semon-facts-source-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let options = crate::Options {
            claude_home: root.join("claude"),
            claude_json: root.join(".claude.json"),
            codex_home: root.join("codex"),
            copilot_home: root.join("copilot"),
            proc_root: root.join("proc"),
            cache: root.join("index.json"),
            all: true,
            since: Duration::from_secs(86_400),
            session: None,
            index_recovery: Default::default(),
            facts: None,
            annotations: root.join("annotations.jsonl"),
            scan_window: false,
        };
        fs::create_dir_all(options.proc_root.join("sys/kernel")).unwrap();
        fs::write(options.proc_root.join("locks"), "").unwrap();
        fs::write(options.proc_root.join("sys/kernel/hostname"), "test-host\n").unwrap();
        fs::create_dir_all(&options.claude_home).unwrap();
        fs::create_dir_all(&options.codex_home).unwrap();
        crate::events::CACHE_READS.with(|reads| reads.set(0));
        let mut source = FactsSource::new(&options, "");
        let first = source.facts().unwrap();
        let second = source.facts().unwrap();
        assert_eq!(first, second);
        crate::events::CACHE_READS.with(|reads| assert_eq!(reads.get(), 1));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn facts_carry_only_allowlisted_claude_run_values() {
        let root = env::temp_dir().join(format!(
            "semon-facts-reported-runs-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let options = crate::Options {
            claude_home: root.join("claude"),
            claude_json: root.join(".claude.json"),
            codex_home: root.join("codex"),
            copilot_home: root.join("copilot"),
            proc_root: root.join("proc"),
            cache: root.join("index.json"),
            all: true,
            since: Duration::from_secs(86_400),
            session: None,
            index_recovery: Default::default(),
            facts: None,
            annotations: root.join("annotations.jsonl"),
            scan_window: false,
        };
        fs::create_dir_all(options.proc_root.join("sys/kernel")).unwrap();
        fs::write(options.proc_root.join("locks"), "").unwrap();
        fs::write(options.proc_root.join("sys/kernel/hostname"), "fixture\n").unwrap();
        fs::create_dir_all(&options.claude_home).unwrap();
        fs::create_dir_all(&options.codex_home).unwrap();
        fs::write(
            &options.claude_json,
            serde_json::json!({
                "oauthAccount":{"emailAddress":"fixture-facts@example.invalid","accountUuid":"fixture-facts-account"},
                "projects":{"/private/project/path":{
                    "lastSessionId":"fixture-run","lastStartTime":1234,"lastCost":0.5,
                    "lastDuration":10,"lastAPIDuration":7,"lastToolDuration":2,
                    "lastLinesAdded":3,"lastLinesRemoved":1,"privateProjectValue":"project-secret",
                    "lastModelUsage":{"claude-opus-5[1m]":{
                        "inputTokens":10,"outputTokens":20,"thinkingTokens":4,
                        "cacheReadInputTokens":30,"cacheCreationInputTokens":5,
                        "webSearchRequests":1,"costUSD":0.5,"privateModelValue":"model-secret"
                    }}
                }}
            })
            .to_string(),
        )
        .unwrap();

        let facts = local_facts(&options, "").unwrap();
        assert_eq!(facts.reported_runs.len(), 1);
        let serialized = serde_json::to_string(&facts).unwrap();
        for secret in [
            "fixture-facts@example.invalid",
            "fixture-facts-account",
            "/private/project/path",
            "project-secret",
            "model-secret",
        ] {
            assert!(!serialized.contains(secret));
        }
        assert!(serialized.contains("fixture-run"));
        assert!(serialized.contains("inputTokens"));
        fs::remove_dir_all(root).unwrap();
    }

    /// SQLite retains reported runs after the live source overwrites them.
    #[test]
    fn reported_runs_persist_after_live_source_overwrite_and_reopen() {
        let root = env::temp_dir().join(format!(
            "semon-facts-reported-runs-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let options = crate::Options {
            claude_home: root.join("claude"),
            claude_json: root.join(".claude.json"),
            codex_home: root.join("codex"),
            copilot_home: root.join("copilot"),
            proc_root: root.join("proc"),
            cache: root.join("index.json"),
            all: true,
            since: Duration::from_secs(86_400),
            session: None,
            index_recovery: Default::default(),
            facts: None,
            annotations: root.join("annotations.jsonl"),
            scan_window: false,
        };
        fs::create_dir_all(options.proc_root.join("sys/kernel")).unwrap();
        fs::write(options.proc_root.join("locks"), "").unwrap();
        fs::write(options.proc_root.join("sys/kernel/hostname"), "fixture\n").unwrap();
        fs::create_dir_all(&options.claude_home).unwrap();
        fs::create_dir_all(&options.codex_home).unwrap();
        // Collect the first live reported run.
        fs::write(
            &options.claude_json,
            serde_json::json!({"projects":{"/p":{"lastSessionId":"first-run","lastStartTime":1000,"lastCost":0.25}}})
                .to_string(),
        )
        .unwrap();
        let facts = local_facts(&options, "").unwrap();
        let ids: BTreeSet<&str> = facts
            .reported_runs
            .iter()
            .map(|run| run.last_session_id.as_str())
            .collect();
        assert_eq!(ids, BTreeSet::from(["first-run"]));
        // The collector reopens SQLite after the source advances to another run.
        fs::write(
            &options.claude_json,
            serde_json::json!({"projects":{"/p":{"lastSessionId":"second-run","lastStartTime":2000,"lastCost":0.5}}}).to_string(),
        )
        .unwrap();
        let next = local_facts(&options, "").unwrap();
        assert_eq!(
            next.reported_runs
                .iter()
                .map(|run| run.last_session_id.as_str())
                .collect::<BTreeSet<_>>(),
            BTreeSet::from(["first-run", "second-run"])
        );
        // Neither run remains in the live file; both come from persisted snapshots.
        fs::write(&options.claude_json, r#"{"projects":{}}"#).unwrap();
        let again = local_facts(&options, "").unwrap();
        assert_eq!(again.reported_runs.len(), 2);
        for (id, start, cost) in [("first-run", 1000, 0.25), ("second-run", 2000, 0.5)] {
            let run = again
                .reported_runs
                .iter()
                .find(|run| run.last_session_id == id)
                .unwrap();
            assert_eq!(run.last_start_time, start);
            assert_eq!(run.last_cost, Some(cost));
        }
        fs::remove_dir_all(root).unwrap();
    }
}
