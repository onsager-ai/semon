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
    owner_log::{OwnerLogOptions, OwnerLogReader},
    schema,
    transcripts::{IndexOptions, index_pass},
};

pub struct IndexerConfig {
    pub database: PathBuf,
    pub transcripts: IndexOptions,
    pub scan_interval: Duration,
    pub kb_dir: Option<PathBuf>,
    pub memory: MemoryOptions,
    pub owner_log: OwnerLogOptions,
}

/// The work currently being performed by the search indexer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndexerPhase {
    Indexing,
    Idle,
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
        .spawn(move || run_indexer_loop(&config, &shutdown, thermal_check, |_| {}))
}

/// Run the single index writer on the calling thread. An unreadable sensor
/// returns `None`. A writer without a thermal gate can supply a constant
/// reading below the resume threshold.
///
/// `on_tick` runs after the database opens, at scan boundaries and during
/// waits, including a thermal pause. Calls during a pass report `Indexing`;
/// calls between passes report `Idle`.
pub fn run_indexer_loop(
    config: &IndexerConfig,
    shutdown: &AtomicBool,
    mut thermal_check: impl FnMut() -> Option<f64>,
    mut on_tick: impl FnMut(IndexerPhase),
) -> Result<()> {
    let mut db = schema::open(&config.database)?;
    let mut owner_log_reader = OwnerLogReader::new();
    let mut paused = false;
    loop {
        if shutdown.load(Ordering::Acquire) {
            return Ok(());
        }
        on_tick(IndexerPhase::Indexing);
        let mut pace = |delay| {
            wait(delay, shutdown, IndexerPhase::Indexing, &mut on_tick)?;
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
                wait(
                    THERMAL_POLL_INTERVAL,
                    shutdown,
                    IndexerPhase::Indexing,
                    &mut on_tick,
                )?;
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
        if let Err(error) = pace(Duration::ZERO) {
            if shutdown.load(Ordering::Acquire) && error.kind() == io::ErrorKind::Interrupted {
                return Ok(());
            }
            return Err(error.into());
        }
        let report = owner_log_reader.index(&mut db, &config.owner_log)?;
        if report.more_work
            && let Err(error) = pace(config.transcripts.batch_yield)
        {
            if shutdown.load(Ordering::Acquire) && error.kind() == io::ErrorKind::Interrupted {
                return Ok(());
            }
            return Err(error.into());
        }
        if report.more_work {
            if check_shutdown(shutdown).is_err() {
                return Ok(());
            }
            continue;
        }
        if wait(
            config.scan_interval,
            shutdown,
            IndexerPhase::Idle,
            &mut on_tick,
        )
        .is_err()
        {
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

fn wait(
    delay: Duration,
    shutdown: &AtomicBool,
    phase: IndexerPhase,
    on_tick: &mut impl FnMut(IndexerPhase),
) -> io::Result<()> {
    let start = Instant::now();
    loop {
        check_shutdown(shutdown)?;
        on_tick(phase);
        let remaining = delay.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Ok(());
        }
        thread::sleep(remaining.min(CHECK_INTERVAL));
    }
}
