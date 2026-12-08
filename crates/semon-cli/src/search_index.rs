//! Run the index writer as a separate process from the receiver.

use std::{
    io,
    num::{NonZeroU64, NonZeroUsize},
    path::PathBuf,
    time::Duration,
};

use bush_search::{
    indexer::{IndexerConfig, IndexerPhase, run_indexer_loop},
    kb::index_kb_dir,
    memory::{MemoryOptions, MemoryPolicy, index_memory, valid_project_slug},
    owner_log::{OwnerLogOptions, index_owner_log},
    schema,
    transcripts::{IndexOptions, index_pass},
};
use semon_push::Stop;

use crate::{interrupt, sd_notify::Notifier, thermal::Thermal};

pub(crate) const USAGE: &str = "Usage: semon search-index --db PATH [--received-dir PATH] \
     [--exclude-machine ID]... [--local-claude-dir PATH]... [--local-codex-dir PATH]... \
     [--memory-machine ID]... [--memory-project SLUG]... [--local-claude-memory-dir PATH]... \
     [--memory-policy PATH] \
     [--local-host NAME] [--kb-dir PATH] [--owner-log-db PATH] [--batch-max-bytes N] [--poll-interval-secs N] \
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
    let mut owner_log_db = None;
    let mut transcripts = IndexOptions::default();
    let mut scan_interval = Duration::from_secs(15);
    let mut thermal_sensor = None;
    let (mut thermal_pause_c, mut thermal_resume_c) = (75, 65);
    let mut once = false;
    let mut memory_machines = Vec::new();
    let mut memory_projects = Vec::new();
    let mut local_memory_dirs = Vec::new();
    let mut memory_policy = None;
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
        if let Some(path) = argument.strip_prefix("--owner-log-db=") {
            if path.is_empty() {
                return Err("--owner-log-db requires a value".into());
            }
            if owner_log_db.is_some() {
                return Err("--owner-log-db may be specified once".into());
            }
            owner_log_db = Some(PathBuf::from(path));
            continue;
        }
        if let Some(path) = argument.strip_prefix("--memory-policy=") {
            if path.is_empty() {
                return Err("--memory-policy requires a value".into());
            }
            if memory_policy.is_some() {
                return Err("--memory-policy may be specified once".into());
            }
            memory_policy = Some(PathBuf::from(path));
            continue;
        }
        if [
            "--memory-machine",
            "--memory-project",
            "--local-claude-memory-dir",
        ]
        .iter()
        .any(|flag| argument.starts_with(&format!("{flag}=")))
        {
            let (flag, value) = argument.split_once('=').ok_or("invalid memory option")?;
            if value.is_empty() {
                return Err(format!("{flag} requires a value"));
            }
            add_memory_arg(
                flag,
                value,
                &mut memory_machines,
                &mut memory_projects,
                &mut local_memory_dirs,
            )?;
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
            "--memory-machine" | "--memory-project" | "--local-claude-memory-dir" => {
                let flag = argument.as_str();
                let val = value()?;
                if val.is_empty() {
                    return Err(format!("{flag} requires a value"));
                }
                add_memory_arg(
                    flag,
                    &val,
                    &mut memory_machines,
                    &mut memory_projects,
                    &mut local_memory_dirs,
                )?;
            }
            "--memory-policy" => {
                if memory_policy.is_some() {
                    return Err("--memory-policy may be specified once".into());
                }
                let path = value()?;
                if path.is_empty() {
                    return Err("--memory-policy requires a value".into());
                }
                memory_policy = Some(PathBuf::from(path));
            }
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
            "--owner-log-db" => {
                if owner_log_db.is_some() {
                    return Err("--owner-log-db may be specified once".into());
                }
                let path = value()?;
                if path.is_empty() {
                    return Err("--owner-log-db requires a value".into());
                }
                owner_log_db = Some(PathBuf::from(path));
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
    if memory_policy.is_some() && (!memory_machines.is_empty() || !memory_projects.is_empty()) {
        return Err(
            "--memory-policy cannot be combined with --memory-machine or --memory-project".into(),
        );
    }
    if let Some(path) = &memory_policy {
        MemoryPolicy::load(path).map_err(|e| format!("invalid --memory-policy: {e}"))?;
    }
    transcripts.local_host = host
        .or_else(|| semon_sessions::observed_local_hostname(&semon_sessions::Options::default()))
        .unwrap_or_else(|| "localhost".into());
    let memory = MemoryOptions {
        policy_path: memory_policy,
        received_dir: transcripts.received_dir.clone(),
        allowed_received_machines: memory_machines,
        exclude_machines: transcripts.exclude_machines.clone(),
        local_claude_dirs: local_memory_dirs,
        local_host: transcripts.local_host.clone(),
        local_origin: transcripts.local_origin.clone(),
        allowed_projects: memory_projects,
    };
    Ok(Args {
        config: IndexerConfig {
            database,
            transcripts,
            scan_interval,
            kb_dir,
            memory,
            owner_log: OwnerLogOptions {
                db_path: owner_log_db,
            },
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
            thermal.wait_if_hot(&stop, &notifier)
        } else {
            false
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
                if stop.is_stopped() { return Err(io::Error::from(io::ErrorKind::Interrupted).into()); }
                wait_if_hot();
                if stop.is_stopped() { return Err(io::Error::from(io::ErrorKind::Interrupted).into()); }
                let memory_report = index_memory(&mut db, &args.config.memory)?;
                if stop.is_stopped() { return Err(io::Error::from(io::ErrorKind::Interrupted).into()); }
                wait_if_hot();
                if stop.is_stopped() { return Err(io::Error::from(io::ErrorKind::Interrupted).into()); }
                let owner_log_report = index_owner_log(&mut db, &args.config.owner_log)?;
                println!(
                    "search index: indexed={} unavailable={} memory_indexed={} memory_unavailable={} owner_log_indexed={} owner_log_unavailable={}",
                    report.indexed, report.unavailable, memory_report.indexed, memory_report.unavailable,
                    owner_log_report.indexed, owner_log_report.unavailable
                );
                Ok(())
            })
        })
    } else {
        let ready = std::cell::Cell::new(false);
        let mut last_phase = None;
        let result = run_indexer_loop(
            &args.config,
            &stop.flag(),
            || {
                // The materializer's thermal gate handles the thresholds and
                // sends watchdog updates while paused.
                if wait_if_hot() && ready.get() && !stop.is_stopped() {
                    notifier.watchdog_force("indexing");
                }
                Some(0.0)
            },
            |phase| {
                if !ready.get() {
                    notifier.ready("ready");
                    ready.set(true);
                }
                let status = match phase {
                    IndexerPhase::Indexing => "indexing",
                    IndexerPhase::Idle => "idle",
                };
                if last_phase != Some(phase) {
                    notifier.watchdog_force(status);
                    last_phase = Some(phase);
                } else {
                    notifier.watchdog(status);
                }
            },
        );
        if ready.get() {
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

fn add_memory_arg(
    flag: &str,
    value: &str,
    machines: &mut Vec<String>,
    projects: &mut Vec<String>,
    dirs: &mut Vec<PathBuf>,
) -> Result<(), String> {
    match flag {
        "--memory-machine" => {
            if !semon_sessions::is_machine_name(value) {
                return Err("--memory-machine requires a valid machine ID".into());
            }
            machines.push(value.to_owned());
        }
        "--memory-project" => {
            if !valid_project_slug(value) {
                return Err("--memory-project requires a safe project slug".into());
            }
            projects.push(value.to_owned());
        }
        "--local-claude-memory-dir" => dirs.push(PathBuf::from(value)),
        _ => return Err(format!("unknown memory option: {flag}")),
    }
    Ok(())
}
