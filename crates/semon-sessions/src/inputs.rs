//! The input set: native logs/sidecars and transportable compressed history.
//! Copying exactly these, plus the machine's [`crate::Facts`], is enough to
//! rebuild the same model elsewhere. `*.key` files are never in it.
//!
//! - `claude/projects/**/*.jsonl`: transcripts, and subagents' under
//!   `<session>/subagents/agent-<id>.jsonl`;
//! - `claude/projects/**/subagents/agent-<id>.meta.json`: a subagent's
//!   metadata;
//! - `claude/sessions/<pid>.json`: a running Claude process's record;
//! - `codex/sessions/**/*.jsonl` and `codex/archived_sessions/**/*.jsonl`: Codex rollouts.
//! - Native `.jsonl.zst` equivalents: the pusher verifies and publishes their
//!   logical bytes at the corresponding `.jsonl` path before native indexing.

#[cfg(test)]
thread_local! { pub(crate) static DISCOVERY_ENTRIES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) }; }
use std::{
    fs, io,
    path::{Path, PathBuf},
};

use crate::Options;

/// Which agent home a relative path is under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum InputRoot {
    Claude,
    Codex,
    Copilot,
}

impl InputRoot {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Copilot => "copilot",
        }
    }

    pub fn parse(root: &str) -> Option<Self> {
        match root {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            "copilot" => Some(Self::Copilot),
            _ => None,
        }
    }

    /// This root's directory in `options`.
    pub fn home(self, options: &Options) -> &PathBuf {
        match self {
            Self::Claude => &options.claude_home,
            Self::Codex => &options.codex_home,
            Self::Copilot => &options.copilot_home,
        }
    }
}

/// One input file: its root and its path relative to that root, with `/`
/// separators.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Input {
    pub root: InputRoot,
    pub path: String,
}

impl Input {
    pub fn full_path(&self, options: &Options) -> PathBuf {
        let mut full = self.root.home(options).clone();
        full.extend(self.path.split('/'));
        full
    }
}

/// The longest relative path, and the deepest, an input may have.
const MAX_PATH: usize = 1024;
const MAX_DEPTH: usize = 12;

/// Whether `rel` is a path under `root` ("claude" or "codex") that the
/// builder reads. Pure: it touches no file. Rejects an absolute path, an
/// empty, `.` or `..` component, a backslash or control character, and
/// anything outside the input patterns.
pub fn is_input_path(root: &str, rel: &str) -> bool {
    let Some(root) = InputRoot::parse(root) else {
        return false;
    };
    if rel.is_empty()
        || rel.len() > MAX_PATH
        || rel.starts_with('/')
        || rel
            .bytes()
            .any(|byte| byte == b'\\' || byte.is_ascii_control())
    {
        return false;
    }
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.len() > MAX_DEPTH
        || parts
            .iter()
            .any(|part| part.is_empty() || *part == "." || *part == "..")
        // A sealed log's segments live in `<log>.seal/`: nothing under one
        // is an input.
        || parts[..parts.len() - 1]
            .iter()
            .any(|part| crate::sealed::is_seal_dir_name(part))
    {
        return false;
    }
    let name = parts[parts.len() - 1];
    match (root, parts.as_slice()) {
        (InputRoot::Claude, ["sessions", _]) => name
            .strip_suffix(".json")
            .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit())),
        (InputRoot::Claude, ["projects", .., parent, _]) => {
            jsonl(name)
                || (*parent == "subagents"
                    && name
                        .strip_prefix("agent-")
                        .and_then(|rest| rest.strip_suffix(".meta.json"))
                        .is_some_and(|id| !id.is_empty()))
        }
        (InputRoot::Claude, ["projects", _]) => jsonl(name),
        (InputRoot::Codex, ["sessions" | "archived_sessions", .., _]) => jsonl(name),
        (InputRoot::Copilot, ["session-state", _, "events.jsonl"]) => true,
        _ => false,
    }
}

fn jsonl(name: &str) -> bool {
    name.strip_suffix(".jsonl")
        .is_some_and(|stem| !stem.is_empty())
}

// Compressed files are local transport sources, not decoded mirror targets.
// Keep the receiver's existing path allowlist and source/proof format intact.
fn archive_input_path(root: &str, rel: &str) -> bool {
    rel.len() <= MAX_PATH
        && rel
            .strip_suffix(".zst")
            .is_some_and(|plain| plain.ends_with(".jsonl") && is_input_path(root, plain))
}

/// Pinned Codex stores active and archived rollouts beneath these roots.
/// Native compressed archives are transport inputs; the pusher publishes their
/// verified logical JSONL bytes under the corresponding uncompressed path.
pub(crate) fn codex_rollout_dirs(options: &Options) -> [PathBuf; 2] {
    [
        options.codex_home.join("sessions"),
        options.codex_home.join("archived_sessions"),
    ]
}

const CODEX_ROLLOUT_SCAN_ENTRIES_PER_ROOT: usize = 16_384;

/// Local filesystem evidence, independent of the published analytics snapshot.
#[derive(Debug, Default)]
pub struct CompressedCodexRolloutScan {
    pub count: usize,
    pub latest_mtime: Option<chrono::DateTime<chrono::Utc>>,
    pub limit_reached: bool,
    /// A directory was refused or a filesystem error prevented inspection.
    pub incomplete: bool,
}

/// Check the two Codex rollout roots without opening any rollout files.
pub fn scan_compressed_codex_rollouts(options: &Options) -> CompressedCodexRolloutScan {
    let mut scan = CompressedCodexRolloutScan::default();
    // Ignore trailing separators so metadata checks the home itself.
    if !inspect_rollout_dir(options.codex_home.components().as_path(), &mut scan) {
        return scan;
    }
    for root in codex_rollout_dirs(options) {
        let mut remaining = CODEX_ROLLOUT_SCAN_ENTRIES_PER_ROOT;
        scan_compressed_rollout_dir(&root, 1, &mut remaining, &mut scan);
        scan.limit_reached |= remaining == 0;
    }
    scan
}

fn inspect_rollout_dir(dir: &Path, scan: &mut CompressedCodexRolloutScan) -> bool {
    match fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.is_dir() => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        _ => {
            scan.incomplete = true;
            false
        }
    }
}

fn scan_compressed_rollout_dir(
    dir: &Path,
    depth: usize,
    remaining: &mut usize,
    scan: &mut CompressedCodexRolloutScan,
) {
    if !inspect_rollout_dir(dir, scan) {
        return;
    }
    let mut entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => {
            scan.incomplete = true;
            return;
        }
    };
    while *remaining > 0 {
        let Some(entry) = entries.next() else {
            break;
        };
        *remaining -= 1;
        let Ok((kind, entry)) = entry.and_then(|entry| Ok((entry.file_type()?, entry))) else {
            scan.incomplete = true;
            continue;
        };
        let name = entry.file_name();
        if kind.is_dir()
            && depth + 1 < MAX_DEPTH
            && *remaining > 0
            && !crate::sealed::is_seal_dir_name(&name.to_string_lossy())
        {
            scan_compressed_rollout_dir(&entry.path(), depth + 1, remaining, scan);
        } else if kind.is_file()
            && name
                .as_encoded_bytes()
                .strip_suffix(b".jsonl.zst")
                .is_some_and(|stem| !stem.is_empty())
        {
            scan.count += 1;
            match entry.metadata().and_then(|metadata| metadata.modified()) {
                Ok(modified) => scan.latest_mtime = scan.latest_mtime.max(Some(modified.into())),
                Err(_) => scan.incomplete = true,
            }
        }
    }
}

/// A traversal cursor owned by the native producer. Each step bounds both
/// accepted sources and directory entries, including unrelated files. ReadDir
/// handles are retained only along the current path (at most MAX_DEPTH), so a
/// large flat directory does not become an in-memory listing.
pub(crate) struct Discovery {
    roots: std::vec::IntoIter<(InputRoot, String)>,
    stack: Vec<DiscoveryDir>,
    complete: bool,
    archived: Option<std::vec::IntoIter<Input>>,
}
struct DiscoveryDir {
    root: InputRoot,
    relative: String,
    entries: fs::ReadDir,
}
pub(crate) struct DiscoveryPage {
    pub(crate) inputs: Vec<Input>,
    pub(crate) examined: usize,
    pub(crate) complete: bool,
}
impl Default for Discovery {
    fn default() -> Self {
        Self {
            roots: vec![
                (InputRoot::Claude, "projects".into()),
                (InputRoot::Claude, "sessions".into()),
                (InputRoot::Codex, "sessions".into()),
                (InputRoot::Codex, "archived_sessions".into()),
                (InputRoot::Copilot, "session-state".into()),
            ]
            .into_iter(),
            stack: Vec::new(),
            complete: false,
            archived: None,
        }
    }
}
impl Discovery {
    pub(crate) fn current_native() -> Self {
        Self {
            archived: Some(Vec::new().into_iter()),
            ..Self::default()
        }
    }

    fn open(&mut self, options: &Options, root: InputRoot, relative: String) -> io::Result<()> {
        let path = root.home(options).join(&relative);
        // Match native discovery's custody boundary: never follow symlinks.
        if fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Ok(());
        }
        match fs::read_dir(path) {
            Ok(entries) => self.stack.push(DiscoveryDir {
                root,
                relative,
                entries,
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }
    pub(crate) fn next(
        &mut self,
        options: &Options,
        sources: usize,
        entries: usize,
    ) -> io::Result<DiscoveryPage> {
        if sources == 0 || entries == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Native discovery requires a positive budget",
            ));
        }
        if self.archived.is_none() {
            let sources = if options.facts.is_none() && !crate::catalog::sqlite_page_ready(options)?
            {
                crate::archive::Archive::new(crate::archive::standalone_dir(&options.cache))
                    .missing_sources(options)?
            } else {
                Vec::new()
            };
            self.archived = Some(
                sources
                    .into_iter()
                    .map(|native| Input {
                        root: InputRoot::parse(&native.root).expect("validated archive root"),
                        path: native.path,
                    })
                    .collect::<Vec<_>>()
                    .into_iter(),
            );
        }
        let mut page = DiscoveryPage {
            inputs: Vec::new(),
            examined: 0,
            complete: self.complete,
        };
        while !self.complete && page.inputs.len() < sources && page.examined < entries {
            if self.stack.is_empty() {
                let Some((root, relative)) = self.roots.next() else {
                    let Some(input) = self
                        .archived
                        .as_mut()
                        .expect("archive discovery initialized")
                        .next()
                    else {
                        self.complete = true;
                        break;
                    };
                    page.examined += 1;
                    page.inputs.push(input);
                    continue;
                };
                page.examined += 1;
                self.open(options, root, relative)?;
                continue;
            }
            let directory = self.stack.last_mut().expect("directory exists");
            let Some(entry) = directory.entries.next() else {
                self.stack.pop();
                continue;
            };
            page.examined += 1;
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let root = directory.root;
            let relative = format!("{}/{name}", directory.relative);
            let kind = entry.file_type()?;
            if kind.is_dir() && relative.split('/').count() < MAX_DEPTH {
                self.open(options, root, relative)?;
            } else if kind.is_file()
                && relative.ends_with(".jsonl")
                && is_input_path(root.as_str(), &relative)
            {
                page.inputs.push(Input {
                    root,
                    path: relative,
                });
            }
        }
        page.inputs.sort();
        page.complete = self.complete;
        #[cfg(test)]
        DISCOVERY_ENTRIES.with(|count| count.set(count.get() + page.examined as u64));
        Ok(page)
    }
}

/// Every input file under the homes `options` names, sorted. Directories are
/// walked without following symbolic links, and only regular files whose
/// path passes [`is_input_path`] are listed.
pub fn inputs(options: &Options) -> io::Result<Vec<Input>> {
    native_inventory(options, false)
}

/// Receiver recovery also discovers seal manifests whose plain source is gone.
pub(crate) fn receiver_seal_inputs(options: &Options) -> io::Result<Vec<Input>> {
    native_inventory(options, true)
}

fn native_inventory(options: &Options, seals: bool) -> io::Result<Vec<Input>> {
    let mut found = Vec::new();
    for (root, top) in [
        (InputRoot::Claude, "projects"),
        (InputRoot::Claude, "sessions"),
        (InputRoot::Codex, "sessions"),
        (InputRoot::Codex, "archived_sessions"),
        (InputRoot::Copilot, "session-state"),
    ] {
        walk(
            root,
            &root.home(options).join(top),
            top.to_owned(),
            &mut found,
            seals,
        )?;
    }
    found.sort();
    Ok(found)
}

fn walk(
    root: InputRoot,
    dir: &std::path::Path,
    rel: String,
    found: &mut Vec<Input>,
    seals: bool,
) -> io::Result<()> {
    if fs::symlink_metadata(dir).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Ok(());
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let path = format!("{rel}/{name}");
        let kind = entry.file_type()?;
        if kind.is_dir() {
            if crate::sealed::is_seal_dir_name(&name) {
                let raw = path.strip_suffix(".seal").expect("validated seal name");
                if seals && is_input_path(root.as_str(), raw) {
                    found.push(Input {
                        root,
                        path: raw.to_owned(),
                    });
                }
                continue;
            }
            if path.split('/').count() < MAX_DEPTH {
                walk(root, &entry.path(), path, found, seals)?;
            }
        } else if !seals
            && kind.is_file()
            && (is_input_path(root.as_str(), &path) || archive_input_path(root.as_str(), &path))
        {
            found.push(Input { root, path });
        }
    }
    Ok(())
}

#[cfg(test)]
mod discovery_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Fixture {
        root: PathBuf,
        options: Options,
    }
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "semon-discovery-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&root).unwrap();
            let options = Options {
                claude_home: root.join("claude"),
                codex_home: root.join("codex"),
                copilot_home: root.join("copilot"),
                ..Options::default()
            };
            Self { root, options }
        }
        fn write(&self, path: &str) {
            let path = self.root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "native bytes are not read during discovery").unwrap();
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.root).unwrap();
        }
    }

    #[test]
    fn compressed_codex_rollout_scan_is_quiet_for_missing_or_unrelated_sources() {
        let fixture = Fixture::new();
        let missing = scan_compressed_codex_rollouts(&fixture.options);
        assert_eq!(missing.count, 0);
        assert_eq!(missing.latest_mtime, None);
        assert!(!missing.limit_reached);
        assert!(!missing.incomplete);

        for path in [
            "codex/sessions/2026/12/rollout.jsonl",
            "codex/archived_sessions/other.json.zst",
            "codex/archived_sessions/other.jsonl.zst.tmp",
            "codex/archived_sessions/.jsonl.zst",
            "codex/archived_sessions/old.jsonl.seal/part.jsonl.zst",
            "codex/other.jsonl.zst",
            "claude/projects/log.jsonl.zst",
        ] {
            fixture.write(path);
        }
        let scan = scan_compressed_codex_rollouts(&fixture.options);
        assert_eq!(scan.count, 0);
        assert_eq!(scan.latest_mtime, None);
        assert!(!scan.limit_reached);
        assert!(!scan.incomplete);
    }

    #[cfg(unix)]
    #[test]
    fn compressed_codex_rollout_scan_refuses_a_symlinked_home() {
        let mut fixture = Fixture::new();
        fixture.write("outside/sessions/rollout.jsonl.zst");
        std::os::unix::fs::symlink(fixture.root.join("outside"), &fixture.options.codex_home)
            .unwrap();

        for home in ["codex", "codex/"] {
            fixture.options.codex_home = fixture.root.join(home);
            let scan = scan_compressed_codex_rollouts(&fixture.options);
            assert_eq!(scan.count, 0);
            assert_eq!(scan.latest_mtime, None);
            assert!(scan.incomplete);
            assert!(!scan.limit_reached);
        }
    }

    #[test]
    fn compressed_codex_rollout_scan_counts_both_roots_and_reports_newest_mtime() {
        let fixture = Fixture::new();
        for (path, timestamp) in [
            (
                "codex/sessions/2026/12/rollout-active.jsonl.zst",
                1_800_000_000,
            ),
            (
                "codex/archived_sessions/rollout-old.jsonl.zst",
                1_700_000_000,
            ),
        ] {
            fixture.write(path);
            fs::File::open(fixture.root.join(path))
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(timestamp))
                .unwrap();
        }
        let scan = scan_compressed_codex_rollouts(&fixture.options);
        assert_eq!(scan.count, 2);
        assert_eq!(scan.latest_mtime.unwrap().timestamp(), 1_800_000_000);
        assert!(!scan.limit_reached);
        assert!(!scan.incomplete);
    }

    #[test]
    fn compressed_codex_rollout_scan_bounds_entries_and_depth() {
        let fixture = Fixture::new();
        fixture.write("codex/sessions/a.jsonl.zst");
        fixture.write("codex/sessions/b.jsonl.zst");
        fixture.write(&format!(
            "codex/sessions/{}too-deep.jsonl.zst",
            "nested/".repeat(MAX_DEPTH)
        ));
        let root = fixture.options.codex_home.join("sessions");
        let mut scan = CompressedCodexRolloutScan::default();
        let mut remaining = 100;
        scan_compressed_rollout_dir(&root, 1, &mut remaining, &mut scan);
        assert_eq!(scan.count, 2);

        let mut scan = CompressedCodexRolloutScan::default();
        let mut remaining = 1;
        scan_compressed_rollout_dir(&root, 1, &mut remaining, &mut scan);
        assert_eq!(remaining, 0);
        assert!(scan.count <= 1);
    }

    #[test]
    fn transport_discovers_compressed_native_logs_without_broadening_mirror_targets() {
        let fixture = Fixture::new();
        for path in [
            "claude/projects/project/history.jsonl.zst",
            "codex/sessions/2026/rollout.jsonl.zst",
            "codex/archived_sessions/old.jsonl.zst",
            "copilot/session-state/session/events.jsonl.zst",
        ] {
            fixture.write(path);
        }
        for path in [
            "codex/archived_sessions/.jsonl.zst",
            "codex/archived_sessions/auth.json.zst",
            "codex/archived_sessions/rollout.jsonl.zst.zst",
            "codex/archived_sessions/rollout.jsonl.seal/part.jsonl.zst",
            "claude/settings.json.zst",
        ] {
            fixture.write(path);
        }
        let found = inputs(&fixture.options).unwrap();
        assert_eq!(found.len(), 4);
        for input in found {
            assert!(archive_input_path(input.root.as_str(), &input.path));
            assert!(!is_input_path(input.root.as_str(), &input.path));
        }
        assert!(!archive_input_path("codex", "sessions/../auth.jsonl.zst"));
    }

    #[test]
    fn discovery_bounds_unrelated_directory_work_and_resumes_without_losing_sources() {
        let fixture = Fixture::new();
        for index in 0..1000 {
            fixture.write(&format!("claude/projects/project/unrelated-{index}.txt"));
        }
        for index in 0..43 {
            fixture.write(&format!("claude/projects/project/session-{index}.jsonl"));
        }
        fixture.write("claude/projects/project/session-1/subagents/agent-child.jsonl");
        fixture.write("claude/projects/project/session-1/subagents/agent-child.meta.json");
        fixture.write("codex/archived_sessions/2026/rollout.jsonl");
        fixture.write("copilot/session-state/session/events.jsonl");
        let expected: Vec<_> = inputs(&fixture.options)
            .unwrap()
            .into_iter()
            .filter(|input| input.path.ends_with(".jsonl"))
            .collect();
        let mut discovery = Discovery::default();
        let mut found = Vec::new();
        let mut pages = 0;
        loop {
            let page = discovery.next(&fixture.options, 3, 17).unwrap();
            assert!(page.examined <= 17);
            assert!(page.inputs.len() <= 3);
            pages += 1;
            found.extend(page.inputs);
            if page.complete {
                break;
            }
            assert!(
                pages < 200,
                "traversal must make progress even through unrelated entries"
            );
        }
        assert!(pages > 50, "unrelated entries must consume the work budget");
        found.sort();
        assert_eq!(found, expected);
        let done = discovery.next(&fixture.options, 3, 17).unwrap();
        assert!(done.complete && done.inputs.is_empty() && done.examined == 0);
    }
    #[cfg(unix)]
    #[test]
    fn discovery_never_follows_directory_or_file_symlinks() {
        let fixture = Fixture::new();
        fixture.write("outside/hidden.jsonl");
        fixture.write("claude/projects/real/session.jsonl");
        std::os::unix::fs::symlink(
            fixture.root.join("outside"),
            fixture.options.claude_home.join("projects/linked"),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            fixture.root.join("outside/hidden.jsonl"),
            fixture.options.claude_home.join("projects/link.jsonl"),
        )
        .unwrap();
        let page = Discovery::default()
            .next(&fixture.options, 64, 512)
            .unwrap();
        assert!(page.complete);
        assert_eq!(
            page.inputs,
            vec![Input {
                root: InputRoot::Claude,
                path: "projects/real/session.jsonl".into()
            }]
        );
    }
}
