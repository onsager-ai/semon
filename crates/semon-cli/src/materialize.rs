//! Native analytics publication over local and enrolled receiver sources.

use std::{
    collections::BTreeSet,
    fs, io,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use semon_sessions::{AnalyticsWriterConfig, Options, ReceivedAnalyticsSource, ReceivedMachines};

use crate::{MaterializeArgs, drain_warehouse, interrupt};

pub(crate) struct ReceivedArgs {
    pub dir: PathBuf,
    pub no_local: bool,
    pub exclude: Vec<String>,
}

enum Selection {
    Include,
    Excluded,
    LocalCopy,
    UnknownHost,
}

fn matches_name(source: &ReceivedAnalyticsSource, name: &str) -> bool {
    source.id == name || matches_host(source, name)
}

fn matches_host(source: &ReceivedAnalyticsSource, name: &str) -> bool {
    [source.owner_name.as_deref(), source.hostname.as_deref()]
        .into_iter()
        .flatten()
        .any(|alias| alias.trim().eq_ignore_ascii_case(name))
}

fn resolve_targets(
    sources: &[ReceivedAnalyticsSource],
    no_local: bool,
    exclude: &[String],
    local_hostname: Option<&str>,
) -> Vec<Selection> {
    sources
        .iter()
        .map(|source| {
            if !no_local && local_hostname.is_some_and(|host| matches_host(source, host)) {
                Selection::LocalCopy
            } else if exclude.iter().any(|name| matches_name(source, name)) {
                Selection::Excluded
            } else if !no_local
                && (local_hostname.is_none()
                    || (source.owner_name.is_none() && source.hostname.is_none()))
            {
                Selection::UnknownHost
            } else {
                Selection::Include
            }
        })
        .collect()
}

pub(crate) fn run_received(args: MaterializeArgs, received: ReceivedArgs) -> Result<(), String> {
    let mut options = Options {
        since: args.home.window.unwrap_or(semon_sessions::DEFAULT_WINDOW),
        ..args.home.options.clone()
    };
    options.cache = std::path::absolute(&options.cache).map_err(|error| error.to_string())?;
    let local_state = options
        .cache
        .parent()
        .ok_or("--cache requires a file path")?;
    let root = local_state.join("analytics-store");
    let receiver = fs::canonicalize(&received.dir)
        .map_err(|error| format!("--machines {}: {error}", received.dir.display()))?;
    outside_receiver(&root, &receiver)?;
    if !received.no_local {
        // Local admission can compact or archive its source logs.
        for home in [
            &options.claude_home,
            &options.codex_home,
            &options.copilot_home,
        ] {
            outside_receiver(home, &receiver)?;
            if fs::canonicalize(home).is_ok_and(|path| receiver.starts_with(path)) {
                return Err(format!(
                    "local analytics home {} contains --machines DIR",
                    home.display()
                ));
            }
        }
        if let Some(facts) = &options.facts {
            outside_receiver(facts, &receiver)?;
        }
    }
    let machines = ReceivedMachines::new(receiver, &options);
    let local_hostname = semon_sessions::observed_local_hostname(&options);

    let stop = semon_push::Stop::new();
    if args.watch {
        interrupt::stop_on_signal(&stop);
    }
    let result = (|| {
        let mut warned = BTreeSet::new();
        let mut first = true;
        loop {
            let started = Instant::now();
            let sources = machines
                .analytics_sources(&root.join("received-indexes"))
                .map_err(|error| format!("--machines {}: {error}", machines.dir().display()))?;
            let targets = targets_for_pass(
                &sources,
                &received,
                &options,
                local_hostname.as_deref(),
                &mut warned,
            );
            let (batches, more_work) = drain_targets(targets, &args, &root, &stop, started)?;
            if first {
                let progress = if more_work {
                    format!("partial batches={batches} more_work=true")
                } else {
                    "idle more_work=false".to_owned()
                };
                println!(
                    "analytics materialized: store={} status={progress}",
                    root.display()
                );
                first = false;
            }
            if !args.watch || stop.sleep(Duration::from_secs(2)) {
                return Ok(());
            }
        }
    })();
    if args.watch {
        if stop.is_stopped() {
            eprintln!("semon analytics materialize: stopped");
        }
        if interrupt::received()
            && let Err(error) = &result
        {
            eprintln!("semon: {error}");
        }
        interrupt::raise_received();
    }
    result
}

fn outside_receiver(path: &Path, receiver: &Path) -> Result<(), String> {
    let path = std::path::absolute(path).map_err(|error| error.to_string())?;
    for ancestor in path.ancestors() {
        match fs::canonicalize(ancestor) {
            Ok(resolved) if resolved.starts_with(receiver) => {
                return Err(format!(
                    "analytics path {} must be outside --machines DIR",
                    path.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("analytics path {}: {error}", path.display())),
        }
    }
    Ok(())
}

struct Target<'a> {
    options: &'a Options,
    display_name: Option<&'a str>,
    received: Option<&'a ReceivedAnalyticsSource>,
    conflicts: Vec<PathBuf>,
}

fn targets_for_pass<'a>(
    sources: &'a [ReceivedAnalyticsSource],
    received: &ReceivedArgs,
    local: &'a Options,
    local_hostname: Option<&'a str>,
    warned: &mut BTreeSet<String>,
) -> Vec<Target<'a>> {
    let selections = resolve_targets(
        sources,
        received.no_local,
        &received.exclude,
        local_hostname,
    );
    let local_state = local.cache.parent().expect("absolute cache path");
    let state = |source: &ReceivedAnalyticsSource| {
        source
            .options
            .cache
            .parent()
            .expect("received index state")
            .to_path_buf()
    };
    let mut targets = Vec::new();
    if !received.no_local {
        targets.push(Target {
            options: local,
            display_name: local_hostname,
            received: None,
            conflicts: sources
                .iter()
                .filter(|source| {
                    local_hostname.is_none_or(|host| matches_host(source, host))
                        || (source.owner_name.is_none() && source.hostname.is_none())
                })
                .map(state)
                .collect(),
        });
    }
    for (source, selection) in sources.iter().zip(selections) {
        let reason = match selection {
            Selection::Include => None,
            Selection::Excluded => continue,
            Selection::LocalCopy => {
                Some("the received hostname or owner name matches the local hostname")
            }
            Selection::UnknownHost => {
                Some("the local and received hostnames could not be distinguished")
            }
        };
        if let Some(reason) = reason {
            if warned.insert(source.id.clone()) {
                eprintln!(
                    "semon analytics materialize: skipping received machine {} because {reason}",
                    source.id
                );
            }
            continue;
        }
        let mut conflicts: Vec<_> = sources
            .iter()
            .filter(|other| {
                other.id != source.id
                    && source
                        .hostname
                        .as_deref()
                        .zip(other.hostname.as_deref())
                        .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
            })
            .map(state)
            .collect();
        if local_hostname.is_none_or(|host| matches_host(source, host))
            || (source.owner_name.is_none() && source.hostname.is_none())
        {
            conflicts.push(local_state.to_path_buf());
        }
        targets.push(Target {
            options: &source.options,
            display_name: source
                .owner_name
                .as_deref()
                .or(source.hostname.as_deref())
                .or(Some(&source.id)),
            received: Some(source),
            conflicts,
        });
    }
    targets
}

fn drain_targets(
    targets: Vec<Target<'_>>,
    args: &MaterializeArgs,
    root: &Path,
    stop: &semon_push::Stop,
    started: Instant,
) -> Result<(usize, bool), String> {
    let mut batches = 0;
    for (position, target) in targets.into_iter().enumerate() {
        let max_batches = args
            .max_batches
            .map(|limit| limit.get().saturating_sub(batches));
        let max_wall_time = args
            .max_wall_time
            .map(|limit| limit.saturating_sub(started.elapsed()));
        if max_batches == Some(0) || (position > 0 && max_wall_time == Some(Duration::ZERO)) {
            return Ok((batches, true));
        }
        let index = semon_sessions::analytics_index_path(&target.options.cache);
        let machine = target.received.map_or("local", |source| source.id.as_str());
        let initialized =
            semon_sessions::analytics::initialize_shared(&index, root, &target.conflicts, || {
                stop.is_stopped()
            })
            .map_err(|error| format!("machine {machine}: {error}"))?;
        if let Some(source) = target.received {
            source
                .sync_analytics_facts()
                .map_err(|error| format!("machine {machine} facts: {error}"))?;
        }
        let mut config = AnalyticsWriterConfig::new(initialized.binding.namespace, index, root);
        config.machine_display_name = target.display_name.map(str::to_owned);
        config.input_budget = args.input_budget;
        config.max_batches = max_batches.and_then(NonZeroUsize::new);
        config.max_wall_time = args
            .max_wall_time
            .map(|limit| limit.saturating_sub(started.elapsed()));
        if !args.watch {
            config.interval = Duration::ZERO;
        }
        let writer = initialized
            .owner
            .start_warehouse(config, target.options.clone())?;
        let result = drain_warehouse(&writer, target.options, stop);
        batches += writer.committed_batches();
        writer.stop_and_join();
        if result
            .map_err(|error| format!("machine {machine}: {error}"))?
            .is_some()
        {
            return Ok((batches, true));
        }
    }
    Ok((batches, false))
}
