//! Durable Raw write intents in the existing native index database.
use crate::{Input, Options, events::Stat};
use serde::{Deserialize, Serialize};
use std::io;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AppendEvidence {
    pub(crate) generation: String,
    pub(crate) before: Stat,
    pub(crate) after: Stat,
}

impl AppendEvidence {
    pub(crate) fn qualifies(&self, before: &Stat, after: &Stat) -> bool {
        self.generation.len() == 32
            && self.generation.bytes().all(|byte| byte.is_ascii_hexdigit())
            && self.before == *before
            && self.after == *after
            && before.dev == after.dev
            && before.ino == after.ino
            && before.size <= after.size
            && before.changed_ns.is_some()
            && after.changed_ns.is_some()
    }
}

// Content-free evidence for one receiver-owned PID input mutation.
// Other process inputs and semantic facts must remain exactly the same.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RuntimeInputEvidence {
    pub(crate) unaffected: String,
}

/// A receiver-owned write intent. Begin under the receiver's Raw publication
/// fence before touching bytes, then complete under the same fence after fsync.
/// An interrupted/failed write grants no append trust and remains pending work.
/// The caller must verify that `generation` matches its previous custody proof;
/// pass None for untrusted writes, replacements, or ambiguous generations.
pub struct SessionSourceWrite {
    namespace: crate::storage::Namespace,
    _lock: SourceLock,
    options: Options,
    input: Input,
    backend: SourceWriteBackend,
    before: Option<Stat>,
    generation: Option<String>,
    from: u64,
}

enum SourceWriteBackend {
    Sqlite {
        revision: i64,
        previous: Option<AppendEvidence>,
    },
    #[cfg(feature = "postgres")]
    Postgres {
        owner: std::sync::Arc<crate::native_evidence::NativeEvidence>,
        intent: crate::PgRawIntent,
    },
}

impl SessionSourceWrite {
    /// Begin using an admitted source's existing runtime backend. The returned
    /// writer retains that owner and the exclusive Raw fence until completion.
    pub fn begin_in(
        sources: &crate::SessionSources,
        source_key: &str,
        input: &Input,
        generation: Option<&str>,
        from: u64,
    ) -> io::Result<Self> {
        let owner = sources.custody_source(source_key)?;
        #[cfg(feature = "postgres")]
        if owner.storage.is_postgres() {
            if generation.is_some_and(|value| {
                value.len() != 32 || !value.bytes().all(|byte| byte.is_ascii_hexdigit())
            }) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid Raw generation",
                ));
            }
            if !crate::is_input_path(input.root.as_str(), &input.path) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "write intent outside native log allowlist",
                ));
            }
            let namespace = crate::storage::Namespace::new(source_key).map_err(io::Error::other)?;
            let source_lock =
                SourceLock::acquire(&owner.options, &lock_key(&owner.options, input), true)?;
            let before = Stat::of(&input.full_path(&owner.options)).ok();
            let intent = owner.storage.begin_raw_write(input)?;
            return Ok(Self {
                namespace,
                _lock: source_lock,
                options: owner.options.clone(),
                input: input.clone(),
                backend: SourceWriteBackend::Postgres { owner, intent },
                before,
                generation: generation.map(str::to_owned),
                from,
            });
        }
        Self::begin(&owner.options, source_key, input, generation, from)
    }

    pub fn begin(
        options: &Options,
        source_key: &str,
        input: &Input,
        generation: Option<&str>,
        from: u64,
    ) -> io::Result<Self> {
        if !crate::is_input_path(input.root.as_str(), &input.path) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "write intent outside native log allowlist",
            ));
        }
        let namespace = crate::storage::Namespace::new(source_key).map_err(io::Error::other)?;
        let source_lock = SourceLock::acquire(options, &lock_key(options, input), true)?;
        drop(crate::storage::sqlite::open_index(options, &namespace).map_err(io::Error::other)?);
        crate::events::store::resume_runtime_input(
            options,
            input.full_path(options).to_string_lossy().as_ref(),
        )?;
        let before = Stat::of(&input.full_path(options)).ok();
        let (revision, previous) =
            crate::events::store::begin_source_write(options, &namespace, input)?;
        if input.root == crate::InputRoot::Claude && input.path.starts_with("sessions/") {
            let previous_id = crate::read_regular_at_most(&input.full_path(options), 65536)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|value| value["sessionId"].as_str().map(str::to_owned));
            if let Some(id) = previous_id {
                crate::events::store::enqueue_native(options, "claude", &id)?;
            }
            if let Some(pid) = std::path::Path::new(&input.path)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.parse::<u32>().ok())
            {
                crate::events::store::enqueue_pid(options, pid)?;
            }
        }
        Ok(Self {
            namespace,
            _lock: source_lock,
            options: options.clone(),
            input: input.clone(),
            backend: SourceWriteBackend::Sqlite { revision, previous },
            before,
            generation: generation
                .filter(|_| input.path.ends_with(".jsonl"))
                .filter(|value| {
                    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
                })
                .map(str::to_owned),
            from,
        })
    }

    pub fn complete(self, to: u64) -> io::Result<()> {
        let after = Stat::of(&self.input.full_path(&self.options))?;
        let (revision, previous) = match self.backend {
            SourceWriteBackend::Sqlite { revision, previous } => (revision, previous),
            #[cfg(feature = "postgres")]
            SourceWriteBackend::Postgres { owner, intent } => {
                // The host fsyncs before completion. Independently qualify the
                // entire generation under the still-held Raw custody fence.
                use sha2::{Digest, Sha256};
                let path = self.input.full_path(&self.options);
                let mut file = crate::open_input(&path)?;
                let before = Stat::from_metadata(&file.metadata()?)?;
                if before != after || after.size != to {
                    return Err(io::Error::other("Raw completion length changed"));
                }
                let mut hash = Sha256::new();
                use io::Read;
                let mut buffer = [0u8; 64 * 1024];
                loop {
                    let read = file.read(&mut buffer)?;
                    if read == 0 {
                        break;
                    }
                    hash.update(&buffer[..read]);
                }
                if Stat::from_metadata(&file.metadata()?)? != before || Stat::of(&path)? != before {
                    return Err(io::Error::other("Raw changed during completion"));
                }
                let sha256: [u8; 32] = hash.finalize().into();
                let generation = self
                    .generation
                    .unwrap_or_else(|| format!("{:x}", Sha256::digest(sha256))[..32].to_owned());
                return owner.storage.complete_raw_write(
                    intent,
                    &crate::PgRawGeneration {
                        generation,
                        length: to,
                        sha256,
                    },
                );
            }
        };
        let evidence = match (self.generation, self.before) {
            (Some(generation), Some(before))
                if before.size == self.from
                    && after.size == to
                    && before.dev == after.dev
                    && before.ino == after.ino
                    && to >= self.from =>
            {
                let base = previous
                    .filter(|previous| {
                        previous.generation == generation && previous.after == before
                    })
                    .map_or(before, |previous| previous.before);
                Some(AppendEvidence {
                    generation,
                    before: base,
                    after,
                })
            }
            _ => None,
        };
        crate::events::store::complete_source_write(
            &self.options,
            &self.namespace,
            &self.input,
            revision,
            evidence.as_ref(),
        )
    }
}

pub(crate) fn lock_key(options: &Options, input: &Input) -> String {
    if input.path.ends_with(".meta.json") {
        input
            .full_path(options)
            .with_extension("")
            .with_extension("jsonl")
            .to_string_lossy()
            .into_owned()
    } else if input.root == crate::InputRoot::Claude && input.path.starts_with("sessions/") {
        "facts".into()
    } else {
        input.full_path(options).to_string_lossy().into_owned()
    }
}

/// Private advisory locks complement the SQLite revision fences. A crash drops
/// the OS lock, leaving its durable intent available for conservative replay.
pub(crate) struct SourceLock(#[cfg(unix)] std::fs::File);
impl SourceLock {
    pub(crate) fn acquire(options: &Options, path: &str, exclusive: bool) -> io::Result<Self> {
        Self::acquire_inner(options, path, exclusive, false)
    }

    #[cfg(feature = "postgres")]
    pub(crate) fn try_shared(options: &Options, path: &str) -> io::Result<Self> {
        // Never wait for a host writer while holding the runtime reactor mutex:
        // its completion needs that same reactor. Refuse this producer attempt.
        Self::acquire_inner(options, path, false, true)
    }

    #[cfg(unix)]
    fn acquire_inner(
        options: &Options,
        path: &str,
        exclusive: bool,
        nonblocking: bool,
    ) -> io::Result<Self> {
        use sha2::{Digest, Sha256};
        use std::os::unix::{
            fs::{DirBuilderExt, OpenOptionsExt},
            io::AsRawFd,
        };
        let directory = options.cache.with_extension("source-locks");
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(&directory)?;
        if !std::fs::symlink_metadata(&directory)?.file_type().is_dir() {
            return Err(io::Error::other("source lock directory is not regular"));
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(directory.join(format!("{:x}", Sha256::digest(path.as_bytes()))))?;
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("source lock is not regular"));
        }
        // Shared Catalog readers take the facts fence before per-source
        // fences. Writers hold one fence at a time (multi-source relocation
        // sorts its keys), so waiting here preserves the established order.
        let operation = if exclusive {
            libc::LOCK_EX
        } else {
            libc::LOCK_SH
        };
        let operation = operation | if nonblocking { libc::LOCK_NB } else { 0 };
        if unsafe { libc::flock(file.as_raw_fd(), operation) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(file))
    }
    #[cfg(not(unix))]
    fn acquire_inner(
        options: &Options,
        path: &str,
        exclusive: bool,
        nonblocking: bool,
    ) -> io::Result<Self> {
        let _ = (options, path, nonblocking);
        if exclusive {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "receiver custody requires advisory source locks",
            ))
        } else {
            Ok(Self())
        }
    }
}
impl Drop for SourceLock {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            unsafe {
                libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

/// A facts update holds the same durable intent and OS-fence contract as Raw.
/// The producer processes only changed native/runtime dependency selectors.
pub struct SessionFactsWrite {
    namespace: crate::storage::Namespace,
    options: Options,
    before: crate::Facts,
    wanted: crate::Facts,
    push_driven: bool,
    #[cfg(feature = "postgres")]
    postgres: Option<(std::sync::Arc<crate::native_evidence::NativeEvidence>, u64)>,
    _lock: SourceLock,
}
impl SessionFactsWrite {
    /// Journal Facts through an admitted source's runtime backend. Complete
    /// after the host has durably published the exact wanted Facts file.
    pub fn begin_in(
        sources: &crate::SessionSources,
        source_key: &str,
        wanted: &crate::Facts,
    ) -> io::Result<Self> {
        let owner = sources.custody_source(source_key)?;
        #[cfg(feature = "postgres")]
        if owner.storage.is_postgres() {
            let source_lock = SourceLock::acquire(&owner.options, "facts", true)?;
            return Self::begin_postgres_locked(owner, source_key, wanted, source_lock);
        }
        Self::begin(&owner.options, source_key, wanted)
    }

    #[cfg(feature = "postgres")]
    fn begin_postgres_locked(
        owner: std::sync::Arc<crate::native_evidence::NativeEvidence>,
        source_key: &str,
        wanted: &crate::Facts,
        source_lock: SourceLock,
    ) -> io::Result<Self> {
        if owner.options.facts.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "reported Facts path required",
            ));
        }
        let namespace = crate::storage::Namespace::new(source_key).map_err(io::Error::other)?;
        let revision = owner.storage.begin_facts_write(wanted)?;
        Ok(Self {
            namespace,
            options: owner.options.clone(),
            before: crate::Facts::default(),
            wanted: wanted.clone(),
            push_driven: true,
            postgres: Some((owner, revision)),
            _lock: source_lock,
        })
    }

    pub fn begin(options: &Options, source_key: &str, wanted: &crate::Facts) -> io::Result<Self> {
        let namespace = crate::storage::Namespace::new(source_key).map_err(io::Error::other)?;
        let source_lock = Self::lock_for_write(options)?;
        Self::begin_with_source_journal(options, namespace, wanted, true, source_lock)
    }

    pub(crate) fn lock_for_write(options: &Options) -> io::Result<SourceLock> {
        #[cfg(feature = "test-hooks")]
        crate::test_hooks::run(options, "facts_write_wait");
        SourceLock::acquire(options, "facts", true)
    }

    // Keep the fence used to observe incoming facts through journal completion.
    // This receiver's Raw transport still needs ordinary metadata discovery.
    pub(crate) fn begin_observed_locked(
        options: &Options,
        source_key: &str,
        wanted: &crate::Facts,
        source_lock: SourceLock,
    ) -> io::Result<Self> {
        let namespace = crate::storage::Namespace::new(source_key).map_err(io::Error::other)?;
        Self::begin_with_source_journal(options, namespace, wanted, false, source_lock)
    }

    pub(crate) fn begin_observed_for_owner_locked(
        owner: std::sync::Arc<crate::native_evidence::NativeEvidence>,
        source_key: &str,
        wanted: &crate::Facts,
        source_lock: SourceLock,
    ) -> io::Result<Self> {
        #[cfg(feature = "postgres")]
        if owner.storage.is_postgres() {
            return Self::begin_postgres_locked(owner, source_key, wanted, source_lock);
        }
        Self::begin_observed_locked(&owner.options, source_key, wanted, source_lock)
    }

    fn begin_with_source_journal(
        options: &Options,
        namespace: crate::storage::Namespace,
        wanted: &crate::Facts,
        push_driven: bool,
        source_lock: SourceLock,
    ) -> io::Result<Self> {
        let before = options
            .facts
            .as_ref()
            .and_then(|path| crate::read_facts(path).ok())
            .unwrap_or_default();
        crate::events::store::enqueue_facts(options, &namespace, &before, wanted, push_driven)?;
        Ok(Self {
            namespace,
            options: options.clone(),
            before,
            wanted: wanted.clone(),
            push_driven,
            #[cfg(feature = "postgres")]
            postgres: None,
            _lock: source_lock,
        })
    }
    pub fn complete(self) -> io::Result<()> {
        #[cfg(feature = "postgres")]
        if let Some((owner, revision)) = self.postgres {
            let actual = self
                .options
                .facts
                .as_ref()
                .ok_or_else(|| io::Error::other("reported Facts path required"))?;
            if crate::read_facts(actual)? != self.wanted {
                return Err(io::Error::other(
                    "published Facts differ from custody intent",
                ));
            }
            return owner.storage.complete_facts_write(revision, &self.wanted);
        }
        // Re-enqueue after publication; claimed revisions can never ACK a newer
        // facts update, including recovery from a lost acknowledgment.
        crate::events::store::enqueue_facts(
            &self.options,
            &self.namespace,
            &self.before,
            &self.wanted,
            self.push_driven,
        )
    }
}

/// Journal an allowlisted sidecar or process-record dependency before/after a
/// receiver write. Raw JSONL writers use SessionSourceWrite instead.
pub fn invalidate_session_input(options: &Options, input: &Input) -> io::Result<()> {
    if !crate::is_input_path(input.root.as_str(), &input.path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "input outside native allowlist",
        ));
    }
    if input.path.ends_with(".meta.json") {
        let mut log = input.clone();
        log.path = format!("{}.jsonl", input.path.trim_end_matches(".meta.json"));
        return crate::invalidate_session_sources(options, &[log]);
    }
    if input.root == crate::InputRoot::Claude && input.path.starts_with("sessions/") {
        let value: serde_json::Value = std::fs::read(input.full_path(options))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        if let Some(id) = value["sessionId"].as_str() {
            return crate::events::store::enqueue_native(options, "claude", id);
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RelocationEvidence {
    pub(crate) from_path: String,
    pub(crate) native_id: String,
    pub(crate) generation: String,
    pub(crate) length: u64,
    pub(crate) prefix: String,
    pub(crate) before: Stat,
    pub(crate) after: Stat,
}

/// Verify a proposed Codex relocation against the receiver's existing Raw
/// generation. The caller must also validate its custody generation under its
/// Raw publication fence. An indexed exact prefix avoids reading history.
pub fn verify_codex_relocation(
    options: &Options,
    from: &Input,
    to: &Input,
    native_id: &str,
    length: u64,
    expected: &str,
) -> io::Result<bool> {
    if from.root != crate::InputRoot::Codex
        || to.root != crate::InputRoot::Codex
        || !crate::is_input_path("codex", &from.path)
        || !crate::is_input_path("codex", &to.path)
        || from.path.starts_with("archived_sessions/") == to.path.starts_with("archived_sessions/")
        || length == 0
        || expected.len() != 64
        || !expected.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Ok(false);
    }
    let old = from.full_path(options);
    let before = Stat::of(&old)?;
    if before.size < length
        || crate::codex_native_id_prefix(&old, length)?.as_deref() != Some(native_id)
    {
        return Ok(false);
    }
    let matches =
        crate::events::store::verify_relocation_prefix(options, &old, &before, length, expected)?;
    Ok(matches && Stat::of(&old)? == before)
}

#[cfg(feature = "postgres")]
fn verify_codex_relocation_raw(
    options: &Options,
    from: &Input,
    to: &Input,
    native_id: &str,
    length: u64,
    expected: &str,
) -> io::Result<bool> {
    if from.root != crate::InputRoot::Codex
        || to.root != crate::InputRoot::Codex
        || !crate::is_input_path("codex", &from.path)
        || !crate::is_input_path("codex", &to.path)
        || from.path.starts_with("archived_sessions/") == to.path.starts_with("archived_sessions/")
        || length == 0
        || expected.len() != 64
        || !expected.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Ok(false);
    }
    let path = from.full_path(options);
    let before = Stat::of(&path)?;
    if before.size < length
        || crate::codex_native_id_prefix(&path, length)?.as_deref() != Some(native_id)
    {
        return Ok(false);
    }
    use io::Read;
    use sha2::{Digest, Sha256};
    let mut file = crate::sealed::LogFile::open(&path)?;
    let mut remaining = length;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    while remaining > 0 {
        let count = file.read(&mut buffer[..remaining.min(64 * 1024) as usize])?;
        if count == 0 {
            return Ok(false);
        }
        hash.update(&buffer[..count]);
        remaining -= count as u64;
    }
    Ok(format!("{:x}", hash.finalize()) == expected
        && Stat::of(&path)? == before
        && Stat::from_metadata(&file.metadata()?)? == before)
}

/// A native relocation intent fences both paths and survives an interrupted
/// Raw publication in the existing source journal. No source authority is
/// granted here: facts still choose the one current Codex rollout path.
pub struct SessionSourceRelocation {
    options: Options,
    from: Input,
    to: Input,
    native_id: String,
    generation: String,
    length: u64,
    prefix: String,
    before: Stat,
    #[cfg(feature = "postgres")]
    postgres: Option<(
        std::sync::Arc<crate::native_evidence::NativeEvidence>,
        crate::PgRawIntent,
    )>,
    _locks: Vec<SourceLock>,
}
impl SessionSourceRelocation {
    /// Retain both Raw fences and journal the destination on the admitted owner.
    #[allow(clippy::too_many_arguments)]
    pub fn begin_in(
        sources: &crate::SessionSources,
        source_key: &str,
        from: &Input,
        to: &Input,
        native_id: &str,
        generation: &str,
        length: u64,
        prefix: &str,
    ) -> io::Result<Self> {
        let owner = sources.custody_source(source_key)?;
        #[cfg(feature = "postgres")]
        if owner.storage.is_postgres() {
            if from == to {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "relocation paths must differ",
                ));
            }
            let options = &owner.options;
            let mut keys = [lock_key(options, from), lock_key(options, to)];
            keys.sort();
            let locks = keys
                .iter()
                .map(|key| SourceLock::acquire(options, key, true))
                .collect::<io::Result<Vec<_>>>()?;
            if generation.len() != 32
                || !generation.bytes().all(|byte| byte.is_ascii_hexdigit())
                || !verify_codex_relocation_raw(options, from, to, native_id, length, prefix)?
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "native relocation generation is unverified",
                ));
            }
            let before = Stat::of(&from.full_path(options))?;
            let intent = owner.storage.begin_raw_write(to)?;
            return Ok(Self {
                options: options.clone(),
                from: from.clone(),
                to: to.clone(),
                native_id: native_id.into(),
                generation: generation.into(),
                length,
                prefix: prefix.into(),
                before,
                postgres: Some((owner, intent)),
                _locks: locks,
            });
        }
        Self::begin(
            &owner.options,
            from,
            to,
            native_id,
            generation,
            length,
            prefix,
        )
    }

    pub fn begin(
        options: &Options,
        from: &Input,
        to: &Input,
        native_id: &str,
        generation: &str,
        length: u64,
        prefix: &str,
    ) -> io::Result<Self> {
        let mut keys = [lock_key(options, from), lock_key(options, to)];
        keys.sort();
        let locks = keys
            .iter()
            .map(|key| SourceLock::acquire(options, key, true))
            .collect::<io::Result<Vec<_>>>()?;
        if generation.len() != 32
            || !generation.bytes().all(|byte| byte.is_ascii_hexdigit())
            || !verify_codex_relocation(options, from, to, native_id, length, prefix)?
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "native relocation generation is unverified",
            ));
        }
        let before = Stat::of(&from.full_path(options))?;
        crate::invalidate_session_sources(options, &[from.clone(), to.clone()])?;
        Ok(Self {
            options: options.clone(),
            from: from.clone(),
            to: to.clone(),
            native_id: native_id.into(),
            generation: generation.into(),
            length,
            prefix: prefix.into(),
            before,
            #[cfg(feature = "postgres")]
            postgres: None,
            _locks: locks,
        })
    }
    pub fn complete(self) -> io::Result<()> {
        if Stat::of(&self.from.full_path(&self.options))? != self.before {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "relocation source changed during copy",
            ));
        }
        #[cfg(feature = "postgres")]
        if let Some((owner, intent)) = self.postgres {
            use sha2::{Digest, Sha256};
            let path = self.to.full_path(&self.options);
            let before = Stat::of(&path)?;
            if before.size != self.length
                || crate::codex_native_id_prefix(&path, self.length)?.as_deref()
                    != Some(self.native_id.as_str())
            {
                return Err(io::Error::other("relocation destination changed"));
            }
            let mut file = crate::sealed::LogFile::open(&path)?;
            let mut hash = Sha256::new();
            let mut buffer = [0u8; 64 * 1024];
            use io::Read;
            loop {
                let count = file.read(&mut buffer)?;
                if count == 0 {
                    break;
                }
                hash.update(&buffer[..count]);
            }
            let digest: [u8; 32] = hash.finalize().into();
            if digest
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
                != self.prefix
                || Stat::of(&path)? != before
                || Stat::from_metadata(&file.metadata()?)? != before
                || Stat::of(&self.from.full_path(&self.options))? != self.before
            {
                return Err(io::Error::other("relocation bytes changed"));
            }
            return owner.storage.complete_raw_write(
                intent,
                &crate::PgRawGeneration {
                    generation: self.generation,
                    length: self.length,
                    sha256: digest,
                },
            );
        }
        let evidence = RelocationEvidence {
            from_path: self
                .from
                .full_path(&self.options)
                .to_string_lossy()
                .into_owned(),
            native_id: self.native_id,
            generation: self.generation,
            length: self.length,
            prefix: self.prefix,
            before: self.before,
            after: Stat::of(&self.to.full_path(&self.options))?,
        };
        crate::events::store::complete_relocation(&self.options, &self.to, &evidence)
    }
}

/// Bounded discovery hints for an already indexed native Codex identity.
/// These paths grant no selection or control authority: a receiver must check
/// its current authoritative inventory and revalidate the native header.
pub fn indexed_codex_sources(options: &Options, native_id: &str) -> io::Result<Vec<Input>> {
    use rusqlite::{Connection, OpenFlags};
    let connection = Connection::open_with_flags(
        crate::events::EventCache::path(&options.cache),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(io::Error::other)?;
    connection
        .busy_timeout(std::time::Duration::from_millis(100))
        .map_err(io::Error::other)?;
    let mut statement = connection.prepare("SELECT DISTINCT source_path FROM session_catalog_sources WHERE lifecycle='current' AND harness='codex' AND native_id=?1 LIMIT 2").map_err(io::Error::other)?;
    let paths = statement
        .query_map([native_id], |row| row.get::<_, String>(0))
        .map_err(io::Error::other)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)?;
    Ok(paths
        .into_iter()
        .filter_map(|path| {
            let relative = std::path::Path::new(&path)
                .strip_prefix(&options.codex_home)
                .ok()?
                .to_str()?;
            crate::is_input_path("codex", relative).then(|| Input {
                root: crate::InputRoot::Codex,
                path: relative.to_owned(),
            })
        })
        .collect())
}
