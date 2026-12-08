//! Run the index writer as a separate process from the receiver.

use std::{
    io,
    num::{NonZeroU64, NonZeroUsize},
    path::PathBuf,
    time::Duration,
};

use bush_search::{
    indexer::{IndexerConfig, run_indexer_loop},
    kb::index_kb_dir,
    schema,
    transcripts::{IndexOptions, index_pass},
};
use semon_push::Stop;

use crate::{interrupt, sd_notify::Notifier, thermal::Thermal};

pub(crate) const USAGE: &str = "Usage: semon search-index --db PATH [--received-dir PATH] \
     [--exclude-machine ID]... [--local-claude-dir PATH]... [--local-codex-dir PATH]... \
     [--local-host NAME] [--kb-dir PATH] [--batch-max-bytes N] [--poll-interval-secs N] \
     [--thermal-sensor off|auto|PATH] [--thermal-pause-c N] [--thermal-resume-c N] [--once]";

pub(crate) struct Args {
    config: IndexerConfig,
    thermal_sensor: Option<PathBuf>,
    thermal_pause_c: i32,
    thermal_resume_c: i32,
    once: bool,
}

pub(crate) fn parse(mut arguments: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut database = None;
    let mut host = None;
    let mut kb_dir = None;
    let mut transcripts = IndexOptions::default();
    let mut scan_interval = Duration::from_secs(15);
    let mut thermal_sensor = None;
    let (mut thermal_pause_c, mut thermal_resume_c) = (75, 65);
    let mut once = false;
    while let Some(argument) = arguments.next() {
        if let Some(path) = argument.strip_prefix("--kb-dir=") {
            if path.is_empty() {
                return Err("--kb-dir requires a value".into());
            }
            if kb_dir.is_some() {
                return Err("--kb-dir may be specified once".into());
            }
            kb_dir = Some(PathBuf::from(path));
            continue;
        }
        let mut value = || {
            arguments
                .next()
                .ok_or_else(|| format!("{argument} requires a value"))
        };
        match argument.as_str() {
            "--db" => database = Some(PathBuf::from(value()?)),
            "--received-dir" if transcripts.received_dir.is_none() => {
                transcripts.received_dir = Some(PathBuf::from(value()?));
            }
            "--received-dir" => return Err("--received-dir may be specified once".into()),
            "--exclude-machine" => transcripts.exclude_machines.push(value()?),
            "--local-claude-dir" => transcripts.local_claude_dirs.push(value()?.into()),
            "--local-codex-dir" => transcripts.local_codex_dirs.push(value()?.into()),
            "--kb-dir" => {
                if kb_dir.is_some() {
                    return Err("--kb-dir may be specified once".into());
                }
                let path = value()?;
                if path.is_empty() {
                    return Err("--kb-dir requires a value".into());
                }
                kb_dir = Some(PathBuf::from(path));
            }
            "--local-host" => {
                let name = value()?;
                if name.trim().is_empty() || name.chars().any(char::is_control) {
                    return Err("--local-host requires a host name".into());
                }
                host = Some(name);
            }
            "--batch-max-bytes" => {
                transcripts.batch_max_bytes = value()?
                    .parse::<NonZeroUsize>()
                    .map_err(|_| "--batch-max-bytes requires a positive integer")?
                    .get();
            }
            "--poll-interval-secs" => {
                let seconds = value()?
                    .parse::<NonZeroU64>()
                    .map_err(|_| "--poll-interval-secs requires a positive integer")?
                    .get();
                scan_interval = Duration::from_secs(seconds);
            }
            "--thermal-sensor" => {
                let sensor = value()?;
                thermal_sensor = (sensor != "off").then(|| PathBuf::from(sensor));
            }
            "--thermal-pause-c" | "--thermal-resume-c" => {
                let degrees = value()?
                    .parse()
                    .map_err(|_| format!("{argument} requires integer degrees Celsius"))?;
                if argument == "--thermal-pause-c" {
                    thermal_pause_c = degrees;
                } else {
                    thermal_resume_c = degrees;
                }
            }
            "--once" => once = true,
            "-h" | "--help" => return Err(USAGE.into()),
            _ => return Err(format!("unknown search-index argument: {argument}")),
        }
    }
    if thermal_resume_c >= thermal_pause_c {
        return Err("--thermal-resume-c must be below --thermal-pause-c".into());
    }
    let database = database.ok_or("search-index requires --db PATH")?;
    transcripts.local_host = host
        .or_else(|| semon_sessions::observed_local_hostname(&semon_sessions::Options::default()))
        .unwrap_or_else(|| "localhost".into());
    Ok(Args {
        config: IndexerConfig {
            database,
            transcripts,
            scan_interval,
            kb_dir,
        },
        thermal_sensor,
        thermal_pause_c,
        thermal_resume_c,
        once,
    })
}

pub(crate) fn run(args: Args) -> Result<(), String> {
    let stop = Stop::new();
    interrupt::stop_on_signal(&stop);
    let notifier = Notifier::new();
    let thermal = args
        .thermal_sensor
        .as_deref()
        .map(|sensor| Thermal::new(Some(sensor), args.thermal_pause_c, args.thermal_resume_c));
    let wait_if_hot = || {
        if let Some(thermal) = &thermal {
            thermal.wait_if_hot(&stop, &notifier);
        }
    };
    let result = if args.once {
        schema::open(&args.config.database).and_then(|mut db| {
            index_pass(&mut db, &args.config.transcripts, |delay| {
                if stop.sleep(delay) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                wait_if_hot();
                if stop.is_stopped() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                Ok(())
            })
            .and_then(|report| {
                if let Some(dir) = &args.config.kb_dir {
                    if stop.is_stopped() {
                        return Err(io::Error::from(io::ErrorKind::Interrupted).into());
                    }
                    wait_if_hot();
                    if stop.is_stopped() {
                        return Err(io::Error::from(io::ErrorKind::Interrupted).into());
                    }
                    index_kb_dir(&mut db, &args.config.transcripts.local_host, Some(dir))?;
                }
                println!(
                    "search index: indexed={} unavailable={}",
                    report.indexed, report.unavailable
                );
                Ok(())
            })
        })
    } else {
        let mut ready = false;
        let result = run_indexer_loop(
            &args.config,
            &stop.flag(),
            || {
                // The materializer's thermal gate handles the thresholds and
                // sends watchdog updates while paused.
                wait_if_hot();
                Some(0.0)
            },
            || {
                if ready {
                    notifier.watchdog("indexing");
                } else {
                    notifier.ready("ready");
                    ready = true;
                }
            },
        );
        if ready {
            notifier.stopping();
        }
        result
    };
    match result {
        Err(error)
            if stop.is_stopped()
                && error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == io::ErrorKind::Interrupted) =>
        {
            Ok(())
        }
        result => result.map_err(|error| format!("search-index: {error}")),
    }
}
