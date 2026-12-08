//! Shared filesystem operations for published analytics reports.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard},
    time::Duration,
};

use chrono::DateTime;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::analytics_api::FileStamp;

pub(crate) const REFRESH_INTERVAL: Duration = Duration::from_secs(300);
pub(crate) const STALE_AFTER_SECONDS: i64 = 900;

pub(crate) fn directory(root: &Path, report: &str) -> PathBuf {
    root.join("analytics/published").join(report)
}

pub(crate) fn millis(stamp: &str) -> Option<i64> {
    stamp.ends_with('Z').then_some(())?;
    Some(DateTime::parse_from_rfc3339(stamp).ok()?.timestamp_millis())
}

pub(crate) fn age_seconds(now: i64, as_of: i64) -> i64 {
    now.saturating_sub(as_of).max(0) / 1000
}

pub(crate) fn freshness(mut payload: Value, now: i64, as_of: i64) -> Value {
    let age = age_seconds(now, as_of);
    payload["snapshot_age_seconds"] = json!(age);
    payload["stale"] = json!(age > STALE_AFTER_SECONDS);
    payload["stale_after_seconds"] = json!(STALE_AFTER_SECONDS);
    payload
}

pub(crate) fn try_live(
    lock: &Mutex<()>,
    busy: impl FnOnce() -> Value,
) -> Result<MutexGuard<'_, ()>, Value> {
    lock.try_lock().map_err(|_| busy())
}

fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

fn private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => sync_dir(path.parent().expect("snapshot directory has a parent")),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if !fs::symlink_metadata(path)?.is_dir() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// The caller holds the analytics writer lock. Stage every file before the
/// first rename so a failed render or temporary write leaves old files intact.
pub(crate) fn publish<T: Serialize>(
    root: &Path,
    report: &str,
    snapshots: impl IntoIterator<Item = (&'static str, T)>,
    max_bytes: u64,
) -> io::Result<()> {
    let dir = directory(root, report);
    private_dir(&root.join("analytics/published"))?;
    private_dir(&dir)?;
    let mut staged = Vec::new();
    for (name, envelope) in snapshots {
        let path = dir.join(name);
        let temporary = path.with_extension("json.tmp");
        match fs::remove_file(&temporary) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let bytes = serde_json::to_vec(&envelope)?;
        if bytes.len() as u64 > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "analytics snapshot too large",
            ));
        }
        let mut file = options.open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        staged.push((temporary, path));
    }
    for (temporary, path) in staged {
        fs::rename(temporary, path)?;
    }
    sync_dir(&dir)
}

pub(crate) fn stamp(root: &Path, dir: &Path, path: &Path) -> io::Result<FileStamp> {
    for dir in [
        &root.join("analytics"),
        &root.join("analytics/published"),
        dir,
    ] {
        if !fs::symlink_metadata(dir)?.is_dir() {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    FileStamp::regular(&fs::symlink_metadata(path)?)
}

pub(crate) fn read<T: DeserializeOwned>(path: &Path, max_bytes: u64) -> io::Result<(FileStamp, T)> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let stamp = FileStamp::regular(&file.metadata()?)?;
    if stamp.len > max_bytes {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::with_capacity(stamp.len as usize);
    file.take(max_bytes + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok((stamp, serde_json::from_slice(&bytes)?))
}
