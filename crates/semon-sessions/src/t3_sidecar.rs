//! Origin-local, body-free T3 report data.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{self, BufReader, Read, Write},
    path::Path,
};

use chrono::{DateTime, NaiveDate, Utc};
use semon_asi::projection::t3::{
    EtaExtract, InteractionHour, Lineage, LineageCoverage, PromptTriageEntry, Run, Snapshot,
    Thread, Wait, WbMessage,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::ProgressControl;

const DIRECTORY: &str = "t3-telemetry";
const OPEN_TASKS: &str = "open-tasks.json.zst";
pub const HOT_FILE: &str = "local-t3-telemetry.json";
const HOT_LIMIT: usize = 4_500_000;
pub(crate) const RETAIN_DAYS: i64 = 185;
const DAY_MS: i64 = 86_400_000;

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Daily {
    wb_messages: Vec<WbMessage>,
    eta_extracts: Vec<EtaExtract>,
    prompt_triage: Vec<PromptTriageEntry>,
}

pub(crate) fn open_message_ids(messages: &[WbMessage]) -> HashSet<String> {
    let mut completed = HashMap::new();
    for row in messages.iter().filter(|row| row.kind == "result") {
        if let Some(id) = row.re.as_deref() {
            let latest = completed.entry(id).or_insert(row.observed_at);
            *latest = (*latest).max(row.observed_at);
        }
    }
    let mut open_tasks = HashSet::new();
    let mut ids = HashSet::new();
    for row in messages.iter().filter(|row| row.kind == "task") {
        if row
            .wb_id
            .as_deref()
            .is_none_or(|id| completed.get(id).is_none_or(|at| *at < row.observed_at))
        {
            open_tasks.extend(row.wb_id.as_deref());
            ids.insert(row.message_id.clone());
        }
    }
    for row in messages {
        if row.re.as_deref().is_some_and(|id| open_tasks.contains(id)) {
            ids.insert(row.message_id.clone());
        }
    }
    ids
}

fn max_observed_at(snapshot: &Snapshot) -> Option<i64> {
    snapshot
        .wb_messages
        .iter()
        .map(|row| row.observed_at)
        .chain(snapshot.eta_extracts.iter().map(|row| row.observed_at))
        .chain(snapshot.prompt_triage.iter().map(|row| row.observed_at))
        .chain(snapshot.interactions.iter().map(|row| row.latest_at))
        .chain(snapshot.threads.iter().map(|row| row.updated_at))
        .chain(
            snapshot
                .waits
                .iter()
                .map(|row| row.resolved_at.unwrap_or(row.issued_at)),
        )
        .chain(snapshot.runs.iter().map(|row| {
            row.completed_at
                .or(row.started_at)
                .unwrap_or(row.requested_at)
        }))
        .max()
}

/// Keep recent report metadata plus open tasks and their related observations.
pub fn window_sidecar_snapshot(
    snapshot: &Snapshot,
    hot_days: i64,
    max_bytes: usize,
) -> serde_json::Result<Snapshot> {
    let since = max_observed_at(snapshot)
        .unwrap_or_default()
        .saturating_sub(hot_days.saturating_mul(DAY_MS));
    let open = open_message_ids(&snapshot.wb_messages);
    trim_snapshot_to_bytes(
        Snapshot {
            wb_messages: snapshot
                .wb_messages
                .iter()
                .filter(|row| row.observed_at >= since || open.contains(&row.message_id))
                .cloned()
                .collect(),
            eta_extracts: snapshot
                .eta_extracts
                .iter()
                .filter(|row| row.observed_at >= since || open.contains(&row.message_id))
                .cloned()
                .collect(),
            prompt_triage: snapshot
                .prompt_triage
                .iter()
                .filter(|row| row.observed_at >= since)
                .cloned()
                .collect(),
            ..Snapshot::default()
        },
        max_bytes,
    )
}

/// Fit a body-free projection within its JSON byte budget, prioritizing open
/// tasks and their related observations.
pub fn trim_snapshot_to_bytes(
    snapshot: Snapshot,
    max_bytes: usize,
) -> serde_json::Result<Snapshot> {
    if serde_json::to_vec(&snapshot)?.len() <= max_bytes {
        return Ok(snapshot);
    }
    let open = open_message_ids(&snapshot.wb_messages);
    let run_count = snapshot.runs.len();
    let mut rows = Vec::new();
    rows.extend(snapshot.wb_messages.into_iter().map(ReportRow::Message));
    rows.extend(snapshot.eta_extracts.into_iter().map(ReportRow::Eta));
    rows.extend(snapshot.prompt_triage.into_iter().map(ReportRow::Triage));
    rows.extend(snapshot.threads.into_iter().map(ReportRow::Thread));
    rows.extend(snapshot.interactions.into_iter().map(ReportRow::Hour));
    rows.extend(snapshot.waits.into_iter().map(ReportRow::Wait));
    rows.extend(snapshot.runs.into_iter().map(ReportRow::Run));
    rows.sort_by_key(|row| row.priority(&open));
    let has_lineage =
        !snapshot.lineage.dispatches.is_empty() || !snapshot.lineage.child_runs.is_empty();
    let base = Snapshot {
        lineage: snapshot.lineage,
        ..Snapshot::default()
    };
    let mut trimmed = fit_rows(base, &rows, max_bytes)?;
    if has_lineage
        && (!trimmed
            .lineage
            .has_base_rows(&trimmed.threads, &trimmed.runs)
            || serde_json::to_vec(&trimmed)?.len() > max_bytes)
    {
        trimmed = fit_rows(
            Snapshot {
                lineage: Lineage {
                    coverage: LineageCoverage::OmittedForSize,
                    ..Lineage::default()
                },
                ..Snapshot::default()
            },
            &rows,
            max_bytes,
        )?;
    }
    trimmed.runs_truncated = snapshot.runs_truncated || trimmed.runs.len() < run_count;
    Ok(trimmed)
}

fn fit_rows(
    mut snapshot: Snapshot,
    rows: &[ReportRow],
    max_bytes: usize,
) -> serde_json::Result<Snapshot> {
    let optional_keys = r#","wb_messages":[],"eta_extracts":[],"prompt_triage":[]"#.len();
    let overhead = serde_json::to_vec(&snapshot)?.len() + optional_keys;
    let mut remaining = max_bytes.saturating_sub(overhead);
    for row in rows {
        let size = row.bytes()?.len() + 1;
        if size <= remaining {
            row.append_to(&mut snapshot);
            remaining -= size;
        }
    }
    Ok(snapshot)
}

enum ReportRow {
    Message(WbMessage),
    Eta(EtaExtract),
    Triage(PromptTriageEntry),
    Thread(Thread),
    Hour(InteractionHour),
    Wait(Wait),
    Run(Run),
}

impl ReportRow {
    fn priority(&self, open: &HashSet<String>) -> (u8, Reverse<i64>) {
        let (tier, time) = match self {
            Self::Message(row) if open.contains(&row.message_id) => {
                (u8::from(row.kind != "task"), row.observed_at)
            }
            Self::Eta(row) if open.contains(&row.message_id) => (1, row.observed_at),
            Self::Message(row) => (3, row.observed_at),
            Self::Eta(row) => (3, row.observed_at),
            Self::Triage(row) => (3, row.observed_at),
            Self::Thread(row) => (2, row.updated_at),
            Self::Hour(row) => (2, row.latest_at),
            Self::Wait(row) => (2, row.resolved_at.unwrap_or(row.issued_at)),
            Self::Run(row) => (
                2,
                row.completed_at
                    .or(row.started_at)
                    .unwrap_or(row.requested_at),
            ),
        };
        (tier, Reverse(time))
    }

    fn bytes(&self) -> serde_json::Result<Vec<u8>> {
        match self {
            Self::Message(row) => serde_json::to_vec(row),
            Self::Eta(row) => serde_json::to_vec(row),
            Self::Triage(row) => serde_json::to_vec(row),
            Self::Thread(row) => serde_json::to_vec(row),
            Self::Hour(row) => serde_json::to_vec(row),
            Self::Wait(row) => serde_json::to_vec(row),
            Self::Run(row) => serde_json::to_vec(row),
        }
    }

    fn append_to(&self, snapshot: &mut Snapshot) {
        match self {
            Self::Message(row) => snapshot.wb_messages.push(row.clone()),
            Self::Eta(row) => snapshot.eta_extracts.push(row.clone()),
            Self::Triage(row) => snapshot.prompt_triage.push(row.clone()),
            Self::Thread(row) => snapshot.threads.push(row.clone()),
            Self::Hour(row) => snapshot.interactions.push(row.clone()),
            Self::Wait(row) => snapshot.waits.push(row.clone()),
            Self::Run(row) => snapshot.runs.push(row.clone()),
        }
    }
}

fn day(ms: i64) -> Option<NaiveDate> {
    DateTime::<Utc>::from_timestamp_millis(ms).map(|time| time.date_naive())
}

fn shard_date(name: &str) -> Option<NaiveDate> {
    let date = name.strip_prefix("dt=")?.strip_suffix(".json.zst")?;
    if date.len() != 10 {
        return None;
    }
    date.parse().ok()
}

pub(crate) struct Windows {
    open_tasks: Daily,
    days: BTreeMap<NaiveDate, Daily>,
}

impl Windows {
    pub(crate) fn prepare(snapshot: &Snapshot, control: &ProgressControl) -> io::Result<Self> {
        let cutoff = max_observed_at(snapshot)
            .and_then(|at| day(at.saturating_sub((RETAIN_DAYS - 1) * DAY_MS)));
        let open = open_message_ids(&snapshot.wb_messages);
        let mut open_tasks = Daily::default();
        let mut days = BTreeMap::<_, Daily>::new();
        let retain = |ms| day(ms).filter(|date| cutoff.is_none_or(|cutoff| *date >= cutoff));
        for row in &snapshot.wb_messages {
            control.check()?;
            if open.contains(&row.message_id) {
                open_tasks.wb_messages.push(row.clone());
            }
            if let Some(date) = retain(row.observed_at) {
                days.entry(date).or_default().wb_messages.push(row.clone());
            }
        }
        for row in &snapshot.eta_extracts {
            control.check()?;
            if open.contains(&row.message_id) {
                open_tasks.eta_extracts.push(row.clone());
            }
            if let Some(date) = retain(row.observed_at) {
                days.entry(date).or_default().eta_extracts.push(row.clone());
            }
        }
        for row in &snapshot.prompt_triage {
            control.check()?;
            if let Some(date) = retain(row.observed_at) {
                days.entry(date)
                    .or_default()
                    .prompt_triage
                    .push(row.clone());
            }
        }
        Ok(Self { open_tasks, days })
    }

    pub(crate) fn write(self, root: &Path, control: &ProgressControl) -> io::Result<()> {
        control.check()?;
        let dir = root.join(DIRECTORY);
        ensure_directory(&dir)?;
        for (date, data) in &self.days {
            control.check()?;
            write_compressed(&dir.join(format!("dt={date}.json.zst")), data)?;
        }
        write_compressed(&dir.join(OPEN_TASKS), &self.open_tasks)?;
        for entry in fs::read_dir(&dir)? {
            control.check()?;
            let entry = entry?;
            if let Some(date) = entry.file_name().to_str().and_then(shard_date)
                && !self.days.contains_key(&date)
            {
                // A rebuilt source may also empty a day inside the retention window.
                if !entry.file_type()?.is_file() {
                    return Err(io::ErrorKind::InvalidInput.into());
                }
                fs::remove_file(entry.path())?;
            }
        }
        sync_directory(&dir)
    }
}

pub(crate) fn hot_bytes(snapshot: &Snapshot) -> serde_json::Result<Vec<u8>> {
    serde_json::to_vec(&window_sidecar_snapshot(snapshot, 7, HOT_LIMIT)?)
}

pub(crate) fn write_hot(root: &Path, bytes: &[u8]) -> io::Result<()> {
    let path = root.join(HOT_FILE);
    if let Some(file) = open_optional(&path)? {
        let mut previous = Vec::new();
        file.take(bytes.len() as u64 + 1)
            .read_to_end(&mut previous)?;
        if previous == bytes {
            return Ok(());
        }
    }
    write_atomic(&path, |file| file.write_all(bytes))
}

/// Load open tasks and the UTC shards intersecting the report window, with a
/// day of context on either side.
pub fn load_local_t3_sidecar_window(
    root: &Path,
    since_ms: i64,
    through_ms: i64,
) -> io::Result<Option<Snapshot>> {
    match load_local_t3_sidecar_shards(root, since_ms, through_ms)? {
        Some(snapshot) => Ok(Some(snapshot)),
        None => open_optional(&root.join(HOT_FILE))?
            .as_ref()
            .map(decode_hot)
            .transpose(),
    }
}

/// Read window shards, returning `None` when only the hot sidecar may exist.
pub fn load_local_t3_sidecar_shards(
    root: &Path,
    since_ms: i64,
    through_ms: i64,
) -> io::Result<Option<Snapshot>> {
    let dir = root.join(DIRECTORY);
    match fs::symlink_metadata(&dir) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(io::ErrorKind::InvalidInput.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let from = day(since_ms.saturating_sub(DAY_MS));
    let through = day(through_ms.saturating_add(DAY_MS));
    let mut snapshot = Snapshot::default();
    let mut messages = HashSet::new();
    let mut etas = HashSet::new();
    let mut merge = |data: Daily| {
        snapshot.wb_messages.extend(
            data.wb_messages
                .into_iter()
                .filter(|row| messages.insert((row.thread_id.clone(), row.message_id.clone()))),
        );
        snapshot.eta_extracts.extend(
            data.eta_extracts
                .into_iter()
                .filter(|row| etas.insert((row.thread_id.clone(), row.message_id.clone()))),
        );
        // Triage entries occur in exactly one daily shard.
        snapshot.prompt_triage.extend(data.prompt_triage);
    };
    if let Some(open) = read_shard(&dir.join(OPEN_TASKS))? {
        merge(open);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if let Some(date) = entry.file_name().to_str().and_then(shard_date)
            && from.is_none_or(|from| date >= from)
            && through.is_none_or(|through| date <= through)
            && let Some(data) = read_shard(&entry.path())?
        {
            merge(data);
        }
    }
    snapshot.wb_messages.sort_unstable_by(|a, b| {
        (b.observed_at, &b.message_id).cmp(&(a.observed_at, &a.message_id))
    });
    snapshot.eta_extracts.sort_unstable_by(|a, b| {
        (b.observed_at, &b.message_id).cmp(&(a.observed_at, &a.message_id))
    });
    snapshot
        .prompt_triage
        .sort_by_key(|row| Reverse(row.observed_at));
    Ok(Some(snapshot))
}

/// Decode an already opened local hot sidecar under its existing size limit.
pub fn decode_hot(file: &fs::File) -> io::Result<Snapshot> {
    const LIMIT: u64 = 6 * 1024 * 1024;
    if file.metadata()?.len() > LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    serde_json::from_reader(BufReader::new(file.take(LIMIT))).map_err(io::Error::other)
}

fn read_shard(path: &Path) -> io::Result<Option<Daily>> {
    open_optional(path)?
        .map(|file| {
            serde_json::from_reader(BufReader::new(zstd::stream::read::Decoder::new(file)?))
                .map_err(io::Error::other)
        })
        .transpose()
}

/// Recover a corrupt derived cursor from native input while surfacing file
/// access and custody failures.
pub(crate) fn read_compressed<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    let Some(file) = open_optional(path)? else {
        return Ok(None);
    };
    Ok(zstd::stream::read::Decoder::new(file)
        .ok()
        .and_then(|reader| serde_json::from_reader(BufReader::new(reader)).ok()))
}

pub(crate) fn write_compressed(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    if let Some(file) = open_optional(path)?
        && let Ok(reader) = zstd::stream::read::Decoder::new(file)
    {
        let mut existing = Vec::new();
        if reader
            .take(bytes.len() as u64 + 1)
            .read_to_end(&mut existing)
            .is_ok()
            && existing == bytes
        {
            return Ok(());
        }
    }
    write_atomic(path, |file| zstd::stream::copy_encode(&bytes[..], file, 3))
}

fn open_optional(path: &Path) -> io::Result<Option<fs::File>> {
    match crate::read_path::open_input(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn ensure_directory(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(io::ErrorKind::InvalidInput.into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(path)?;
            sync_directory(path.parent().ok_or(io::ErrorKind::InvalidInput)?)
        }
        Err(error) => Err(error),
    }
}

fn write_atomic(
    path: &Path,
    write: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".t3-")
        .tempfile_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    write(temporary.as_file_mut())?;
    temporary.as_file().sync_all()?;
    temporary.persist(path)?;
    sync_directory(parent)
}

fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(id: &str, kind: &str, observed_at: i64) -> WbMessage {
        WbMessage {
            message_id: id.into(),
            thread_id: "fixture".into(),
            observed_at,
            kind: kind.into(),
            wb_id: (kind == "task").then(|| id.to_owned()),
            re: None,
            from_env: None,
            from_thread: None,
            sender_thread_id: None,
            footer_sent_at: None,
            eta_at: None,
            goal_id: None,
        }
    }

    #[test]
    fn the_hot_window_uses_observed_time_and_fits_its_budget() {
        let now = 250 * DAY_MS;
        let mut rows = vec![
            message("open", "task", now - 100 * DAY_MS),
            message("old", "status", now - 8 * DAY_MS),
        ];
        for index in 0..35_000 {
            rows.push(message(
                &format!("{}-{index}", "x".repeat(140)),
                "status",
                now + index,
            ));
        }
        let snapshot = Snapshot {
            wb_messages: rows,
            ..Snapshot::default()
        };
        let hot = window_sidecar_snapshot(&snapshot, 7, HOT_LIMIT).unwrap();
        assert!(serde_json::to_vec(&hot).unwrap().len() <= HOT_LIMIT);
        assert!(hot.wb_messages.len() < snapshot.wb_messages.len());
        assert!(hot.wb_messages.iter().any(|row| row.message_id == "open"));
        assert!(!hot.wb_messages.iter().any(|row| row.message_id == "old"));
        assert!(
            hot.wb_messages
                .iter()
                .any(|row| row.observed_at == now + 34_999)
        );
    }

    #[test]
    fn rewrites_changed_days_and_preserves_open_tasks_outside_retention() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dir = root.join(DIRECTORY);
        let now = 250 * DAY_MS;
        let old = now - 200 * DAY_MS;
        let control = ProgressControl::default();
        let old_task = message("open", "task", old);
        let mut reply = message("reply", "status", old + DAY_MS);
        reply.re = Some("open".into());
        let eta = EtaExtract {
            message_id: reply.message_id.clone(),
            thread_id: reply.thread_id.clone(),
            observed_at: reply.observed_at,
            method: "fixture".into(),
            confidence: "high".into(),
            due_at_utc: Some(old + 2 * DAY_MS),
            relative_minutes: None,
            mismatch_minutes: None,
        };
        let mut snapshot = Snapshot {
            wb_messages: vec![old_task, reply, message("old", "status", old)],
            eta_extracts: vec![eta],
            ..Snapshot::default()
        };
        write_hot(root, &hot_bytes(&snapshot).unwrap()).unwrap();
        let fallback = load_local_t3_sidecar_window(root, now, now)
            .unwrap()
            .unwrap();
        assert_eq!(fallback.wb_messages.len(), 3);
        Windows::prepare(&snapshot, &control)
            .unwrap()
            .write(root, &control)
            .unwrap();
        let old_shard = dir.join(format!("dt={}.json.zst", day(old).unwrap()));
        assert!(old_shard.exists());

        snapshot.wb_messages.extend([
            message("middle", "task", now - DAY_MS),
            message("today", "status", now),
        ]);
        Windows::prepare(&snapshot, &control)
            .unwrap()
            .write(root, &control)
            .unwrap();
        assert!(!old_shard.exists());
        let today = dir.join(format!("dt={}.json.zst", day(now).unwrap()));
        let middle = dir.join(format!("dt={}.json.zst", day(now - DAY_MS).unwrap()));
        let stamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1234);
        for path in [&today, &middle, &dir.join(OPEN_TASKS)] {
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(stamp)
                .unwrap();
        }
        snapshot.wb_messages.push(message("added", "status", now));
        Windows::prepare(&snapshot, &control)
            .unwrap()
            .write(root, &control)
            .unwrap();
        assert_eq!(fs::metadata(&middle).unwrap().modified().unwrap(), stamp);
        assert_eq!(
            fs::metadata(dir.join(OPEN_TASKS))
                .unwrap()
                .modified()
                .unwrap(),
            stamp
        );
        assert_ne!(fs::metadata(&today).unwrap().modified().unwrap(), stamp);
        let from_shards = load_local_t3_sidecar_window(root, now, now)
            .unwrap()
            .unwrap();
        let ids: Vec<_> = from_shards
            .wb_messages
            .iter()
            .map(|row| row.message_id.as_str())
            .collect();
        assert_eq!(ids, ["today", "added", "middle", "reply", "open"]);
        assert_eq!(from_shards.eta_extracts.len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(today).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn refuses_linked_shards_and_directories() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dir = root.join(DIRECTORY);
        let control = ProgressControl::default();
        let snapshot = Snapshot::default();
        let target = root.join("target");
        fs::create_dir(&target).unwrap();
        symlink(&target, &dir).unwrap();
        assert!(load_local_t3_sidecar_window(root, 0, 0).is_err());
        assert!(
            Windows::prepare(&snapshot, &control)
                .unwrap()
                .write(root, &control)
                .is_err()
        );
        fs::remove_file(&dir).unwrap();
        fs::create_dir(&dir).unwrap();
        symlink(target.join("absent"), dir.join(OPEN_TASKS)).unwrap();
        assert!(load_local_t3_sidecar_window(root, 0, 0).is_err());
        assert!(
            Windows::prepare(&snapshot, &control)
                .unwrap()
                .write(root, &control)
                .is_err()
        );
    }
}
