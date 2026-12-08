//! Fleet transcript writer loop for the paired `semon search-index` process.

use std::{
    io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::{
    Result,
    memory::{MemoryOptions, index_memory},
    schema,
    transcripts::{IndexOptions, index_pass},
};

pub struct IndexerConfig {
    pub database: PathBuf,
    pub transcripts: IndexOptions,
    pub scan_interval: Duration,
    pub kb_dir: Option<PathBuf>,
    pub memory: MemoryOptions,
}

const CHECK_INTERVAL: Duration = Duration::from_millis(100);
const THERMAL_POLL_INTERVAL: Duration = Duration::from_secs(5);
const PAUSE_CELSIUS: f64 = 75.0;
const RESUME_CELSIUS: f64 = 65.0;

/// Start the single index writer in a thread. Join it to observe failures.
pub fn spawn_indexer_thread(
    config: IndexerConfig,
    shutdown: Arc<AtomicBool>,
    thermal_check: impl FnMut() -> Option<f64> + Send + 'static,
) -> io::Result<JoinHandle<Result<()>>> {
    thread::Builder::new()
        .name("semon-search-indexer".into())
        .spawn(move || run_indexer_loop(&config, &shutdown, thermal_check, || {}))
}

/// Run the single index writer on the calling thread. An unreadable sensor
/// returns `None`. A writer without a thermal gate can supply a constant
/// reading below the resume threshold.
///
/// `on_tick` runs after the database opens, at scan boundaries and during
/// waits, including a thermal pause. Callers can signal readiness on the first
/// call and rate-limit subsequent watchdog notifications.
pub fn run_indexer_loop(
    config: &IndexerConfig,
    shutdown: &AtomicBool,
    mut thermal_check: impl FnMut() -> Option<f64>,
    mut on_tick: impl FnMut(),
) -> Result<()> {
    let mut db = schema::open(&config.database)?;
    let mut paused = false;
    loop {
        let mut pace = |delay| {
            wait(delay, shutdown, &mut on_tick)?;
            loop {
                let reading = thermal_check().filter(|value| value.is_finite());
                check_shutdown(shutdown)?;
                paused = reading.is_none_or(|value| {
                    if paused {
                        value > RESUME_CELSIUS
                    } else {
                        value >= PAUSE_CELSIUS
                    }
                });
                if !paused {
                    return Ok(());
                }
                wait(THERMAL_POLL_INTERVAL, shutdown, &mut on_tick)?;
            }
        };
        if let Err(error) = index_pass(&mut db, &config.transcripts, &mut pace) {
            if shutdown.load(Ordering::Acquire)
                && error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::Interrupted)
            {
                return Ok(());
            }
            return Err(error);
        }
        if let Some(dir) = &config.kb_dir {
            if let Err(error) = pace(Duration::ZERO) {
                if shutdown.load(Ordering::Acquire) && error.kind() == io::ErrorKind::Interrupted {
                    return Ok(());
                }
                return Err(error.into());
            }
            crate::kb::index_kb_dir(&mut db, &config.transcripts.local_host, Some(dir))?;
        }
        if let Err(error) = pace(Duration::ZERO) {
            if shutdown.load(Ordering::Acquire) && error.kind() == io::ErrorKind::Interrupted {
                return Ok(());
            }
            return Err(error.into());
        }
        index_memory(&mut db, &config.memory)?;
        if wait(config.scan_interval, shutdown, &mut on_tick).is_err() {
            return Ok(());
        }
    }
}

fn check_shutdown(shutdown: &AtomicBool) -> io::Result<()> {
    if shutdown.load(Ordering::Acquire) {
        Err(io::ErrorKind::Interrupted.into())
    } else {
        Ok(())
    }
}

fn wait(delay: Duration, shutdown: &AtomicBool, on_tick: &mut impl FnMut()) -> io::Result<()> {
    let start = Instant::now();
    loop {
        check_shutdown(shutdown)?;
        on_tick();
        let remaining = delay.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok(());
        }
        thread::sleep(remaining.min(CHECK_INTERVAL));
    }
}
