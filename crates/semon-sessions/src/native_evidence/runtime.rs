//! Query observation fences for a row's runtime dependencies. This is a
//! fingerprint, never runtime or control authority, and reads no transcripts.
use super::*;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use sha2::{Digest, Sha256};

const PREFIX: &str = "scoped-v1:";
pub(crate) struct RuntimeObservations {
    facts: Option<crate::Facts>,
    local: bool,
    codex_locks_known: bool,
    pids: BTreeMap<String, Vec<crate::model::PidFile>>,
    names: BTreeMap<(String, String), usize>,
    runs: BTreeMap<String, Vec<usize>>,
    connection: Option<Connection>,
    fallback: Option<String>,
}
/// Runtime dependencies captured for native publication.
pub(crate) struct ScopedRuntimeObservations(RuntimeObservations);
impl ScopedRuntimeObservations {
    pub(crate) fn scope(&self, row: &crate::model::summary::CatalogRow) -> io::Result<String> {
        self.0.scope(row)
    }
}
impl RuntimeObservations {
    pub(crate) fn new(options: &Options) -> Self {
        Self::new_measured(options, &mut crate::native_timing::Measurements::default())
    }
    #[cfg(feature = "postgres")]
    pub(crate) fn projection(options: &Options) -> Self {
        let mut observations = Self::fresh_with_store(
            options,
            &mut crate::native_timing::Measurements::default(),
            false,
        );
        observations.fallback = query_runtime_generation(options).ok();
        observations
    }
    pub(crate) fn new_measured(
        options: &Options,
        measurements: &mut crate::native_timing::Measurements,
    ) -> Self {
        let mut observations = Self::fresh_measured(options, measurements);
        let started = measurements.start();
        observations.fallback = query_runtime_generation(options).ok();
        measurements.record("runtime_ctor_fallback", started, 1);
        observations
    }
    /// Only for a publication that captured this initial runtime successfully
    /// and independently rechecks it after deriving all scoped Query rows.
    pub(crate) fn for_publication_measured(
        options: &Options,
        initial_runtime: &str,
        measurements: &mut crate::native_timing::Measurements,
    ) -> ScopedRuntimeObservations {
        Self::publication_measured(options, initial_runtime, measurements, true)
    }
    pub(crate) fn projection_publication_measured(
        options: &Options,
        initial_runtime: &str,
        measurements: &mut crate::native_timing::Measurements,
    ) -> ScopedRuntimeObservations {
        Self::publication_measured(options, initial_runtime, measurements, false)
    }
    fn publication_measured(
        options: &Options,
        initial_runtime: &str,
        measurements: &mut crate::native_timing::Measurements,
        sqlite: bool,
    ) -> ScopedRuntimeObservations {
        let mut observations = Self::fresh_with_store(options, measurements, sqlite);
        observations.fallback = Some(initial_runtime.to_owned());
        observations.into_scoped()
    }
    pub(crate) fn into_scoped(self) -> ScopedRuntimeObservations {
        ScopedRuntimeObservations(self)
    }
    fn fresh_measured(
        options: &Options,
        measurements: &mut crate::native_timing::Measurements,
    ) -> Self {
        Self::fresh_with_store(options, measurements, true)
    }
    fn fresh_with_store(
        options: &Options,
        measurements: &mut crate::native_timing::Measurements,
        sqlite: bool,
    ) -> Self {
        let started = measurements.start();
        let local = options.facts.is_none();
        let (facts, codex_locks_known) = if let Some(path) = &options.facts {
            (
                crate::read_regular_at_most(path, 64 * 1024 * 1024)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<crate::Facts>(&bytes).ok())
                    .unwrap_or_default(),
                true,
            )
        } else {
            let (mut facts, locks_known) = crate::facts::local_runtime_facts_with_locks(options);
            facts.native_names = crate::facts::MachineFacts::Local.native_names(options);
            facts.reported_runs = crate::events::current_reported_runs(&options.claude_json);
            for pid in facts.codex_locks.values() {
                if let Some(start) = proc_start(&options.proc_root, *pid) {
                    facts.proc_starts.insert(*pid, start);
                }
            }
            (facts, locks_known)
        };
        let pids = crate::model::pid_files(
            options,
            &crate::facts::MachineFacts::Recorded(Box::new(facts.clone())),
        );
        measurements.record("runtime_ctor_facts", started, 1);
        Self::from_facts(
            options,
            local,
            facts,
            pids,
            codex_locks_known,
            sqlite,
            measurements,
        )
    }

    pub(crate) fn from_local_capture(
        options: &Options,
        runtime: &crate::facts::LocalRuntime,
        measurements: &mut crate::native_timing::Measurements,
    ) -> Self {
        let mut observations = Self::from_facts(
            options,
            true,
            runtime.facts.clone(),
            runtime.pids.clone(),
            runtime.codex_locks_known(),
            true,
            measurements,
        );
        observations.fallback = Some(runtime.generation.clone());
        observations
    }

    fn from_facts(
        options: &Options,
        local: bool,
        facts: crate::Facts,
        captured_pids: Vec<crate::model::PidFile>,
        codex_locks_known: bool,
        sqlite: bool,
        measurements: &mut crate::native_timing::Measurements,
    ) -> Self {
        let started = measurements.start();
        let mut pids = BTreeMap::<String, Vec<_>>::new();
        let mut names = BTreeMap::new();
        let mut runs = BTreeMap::<String, Vec<_>>::new();
        for pid in captured_pids {
            pids.entry(pid.session.clone()).or_default().push(pid);
        }
        for (index, name) in facts.native_names.iter().enumerate() {
            names.insert((name.harness.clone(), name.native_id.clone()), index);
        }
        for (index, run) in facts.reported_runs.iter().enumerate() {
            runs.entry(run.last_session_id.clone())
                .or_default()
                .push(index);
        }
        measurements.record("runtime_ctor_indices", started, 1);
        let started = measurements.start();
        let connection = sqlite
            .then(|| {
                Connection::open_with_flags(
                    EventCache::path(&options.cache),
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )
                .ok()
            })
            .flatten();
        measurements.record("runtime_ctor_connection", started, 1);
        Self {
            facts: Some(facts),
            local,
            codex_locks_known,
            pids,
            names,
            runs,
            connection,
            fallback: None,
        }
    }
    pub(crate) fn warehouse_liveness(
        &self,
        harness: &str,
        native_id: &str,
    ) -> crate::turn_lifecycle::Liveness {
        use crate::turn_lifecycle::Liveness::{Running, Stopped, Unavailable};
        let Some(facts) = self.facts.as_ref().filter(|facts| {
            facts.version == crate::facts::FACTS_VERSION && facts.offline_since.is_none()
        }) else {
            return Unavailable;
        };
        match harness {
            "claude" => {
                let pids = self.pids.get(native_id).map(Vec::as_slice).unwrap_or(&[]);
                if let Some(pid) = pids.iter().rev().find(|pid| pid.alive) {
                    Running {
                        pid: Some(pid.pid),
                        activity: Some(pid.observed_activity()),
                    }
                } else if pids.iter().any(|pid| !pid.gone) {
                    Unavailable
                } else {
                    Stopped
                }
            }
            "codex" if self.codex_locks_known => match facts.codex_locks.get(native_id) {
                Some(&pid) if facts.proc_starts.contains_key(&pid) => Running {
                    pid: Some(pid),
                    activity: None,
                },
                Some(_) => Unavailable,
                None => Stopped,
            },
            _ => Unavailable,
        }
    }

    pub(crate) fn expected(&self, row: &crate::model::summary::CatalogRow) -> Option<String> {
        let saved = row
            .query
            .as_ref()
            .and_then(|query| query["runtime"].as_str());
        if saved.is_some_and(|runtime| runtime.starts_with(PREFIX)) {
            return self.scope(row).ok();
        }
        if saved == self.fallback.as_deref() {
            return self.fallback.clone();
        }
        self.fallback.clone()
    }
    pub(crate) fn scope(&self, row: &crate::model::summary::CatalogRow) -> io::Result<String> {
        let Some(facts) = &self.facts else {
            return self
                .fallback
                .clone()
                .ok_or_else(|| io::Error::other("runtime observation unavailable"));
        };
        let mut ids = row
            .native_ids
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        if let Some(rows) = row
            .query
            .as_ref()
            .and_then(|query| query["rows"].as_object())
        {
            ids.extend(rows.keys().map(String::as_str));
        }
        let mut cwds = BTreeSet::new();
        let Some(connection) = self.connection.as_ref() else {
            // Without durable source metadata, publication can only bind the
            // aggregate observation held by its producer.
            return self
                .fallback
                .clone()
                .ok_or_else(|| io::Error::other("runtime observation unavailable"));
        };
        let mut cwd = connection
            .prepare("SELECT native_id FROM catalog_native_dependencies WHERE source_path=?1 AND harness='runtime:repo'")
            .map_err(io::Error::other)?;
        for source in &row.sources {
            let value = cwd
                .query_row([source.path.to_string_lossy()], |row| {
                    row.get::<_, Option<String>>(0)
                })
                .optional()
                .map_err(io::Error::other)?
                .flatten();
            if let Some(value) = value {
                cwds.insert(value);
            }
        }
        let repos = cwds
            .iter()
            .map(|cwd| {
                let home = facts.home.as_deref().map(Path::new);
                let (repo, repo_id) = if self.local {
                    (
                        Some(model::repo_of(cwd, home)),
                        crate::repo::repo_id(cwd, home),
                    )
                } else {
                    (
                        facts.repos.get(cwd).cloned(),
                        facts.repo_ids.get(cwd).cloned(),
                    )
                };
                (cwd, repo, repo_id)
            })
            .collect::<Vec<_>>();
        let locks = ids
            .iter()
            .filter_map(|id| facts.codex_locks.get(*id).map(|value| (*id, value)))
            .collect::<Vec<_>>();
        let codex_processes = locks
            .iter()
            .map(|(_, pid)| {
                (
                    *pid,
                    facts.proc_starts.get(pid),
                    facts.runs.get(pid),
                    facts.process_ancestors.get(pid),
                )
            })
            .collect::<Vec<_>>();
        let names = ids
            .iter()
            .filter_map(|id| self.names.get(&(row.harness.clone(), (*id).to_owned())))
            .map(|index| {
                let name = &facts.native_names[*index];
                (
                    &name.native_id,
                    &name.name,
                    &name.source,
                    &name.updated_at,
                    &name.freshness,
                )
            })
            .collect::<Vec<_>>();
        let pids = ids
            .iter()
            .filter_map(|id| self.pids.get(*id))
            .flatten()
            .collect::<Vec<_>>();
        let processes = pids
            .iter()
            .map(|pid| {
                (
                    pid,
                    facts.proc_starts.get(&pid.pid),
                    facts.runs.get(&pid.pid),
                    facts.process_ancestors.get(&pid.pid),
                )
            })
            .collect::<Vec<_>>();
        let runs = ids
            .iter()
            .filter_map(|id| self.runs.get(*id))
            .flatten()
            .map(|index| &facts.reported_runs[*index])
            .collect::<Vec<_>>();
        let bytes = serde_json::to_vec(&(
            facts.version,
            &facts.hostname,
            &facts.home,
            &facts.offline_since,
            repos,
            locks,
            codex_processes,
            names,
            processes,
            runs,
        ))
        .map_err(io::Error::other)?;
        Ok(format!("{PREFIX}{:x}", Sha256::digest(bytes)))
    }
}
