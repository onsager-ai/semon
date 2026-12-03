//! Native analytics publication over local and enrolled receiver sources.

use std::{
    collections::{BTreeSet, VecDeque},
    fs, io,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use semon_asi::store::{MachineIdentity, OriginIdentity, WriterLock};
use semon_sessions::{AnalyticsWriterConfig, Options, ReceivedAnalyticsSource, ReceivedMachines};

use crate::{MaterializeArgs, drain_warehouse, interrupt};

pub(crate) struct ReceivedArgs {
    pub dir: PathBuf,
    pub no_local: bool,
    pub exclude: Vec<String>,
}

fn matches_name(source: &ReceivedAnalyticsSource, name: &str) -> bool {
    source.id == name
        || [source.owner_name.as_deref(), source.hostname.as_deref()]
            .into_iter()
            .flatten()
            .any(|alias| alias.trim().eq_ignore_ascii_case(name))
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
            let (targets, skipped) =
                targets_for_pass(&sources, &received, &options, &root, &mut warned)?;
            let (batches, more_work) = drain_targets(targets, &args, &root, &stop, started)?;
            WriterLock::acquire(&root)
                .and_then(|lock| lock.write_received_status(&skipped))
                .map_err(|error| format!("writing received-status.json: {error}"))?;
            if first {
                let progress = if more_work {
                    format!("partial batches={batches} more_work=true")
                } else {
                    "idle more_work=false".to_owned()
                };
                let names = if skipped.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", skipped.join(", "))
                };
                println!(
                    "analytics materialized: store={} status={progress} skipped={}{names}",
                    root.display(),
                    skipped.len()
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
    display_name: Option<String>,
    received: Option<&'a ReceivedAnalyticsSource>,
    identity: OriginIdentity,
}

fn targets_for_pass<'a>(
    sources: &'a [ReceivedAnalyticsSource],
    received: &ReceivedArgs,
    local: &'a Options,
    root: &Path,
    warned: &mut BTreeSet<String>,
) -> Result<(Vec<Target<'a>>, Vec<String>), String> {
    let manifest =
        semon_sessions::analytics::qualify_shared(root).map_err(|error| error.to_string())?;
    let local_origin =
        (!received.no_local).then(|| semon_sessions::local_analytics_identity(local));
    let local_identity = local_origin
        .as_ref()
        .and_then(OriginIdentity::machine_identity);
    let mut targets = Vec::new();
    let mut skipped = Vec::new();
    if let Some(identity) = local_origin {
        if let Some(manifest) = &manifest {
            manifest
                .check_origin_identity(identity.analytics_namespace.as_deref(), &identity)
                .map_err(|error| error.to_string())?;
        }
        targets.push(Target {
            options: local,
            display_name: semon_sessions::observed_local_hostname(local),
            received: None,
            identity,
        });
    }
    let mut seen: Vec<(&str, MachineIdentity)> = Vec::new();
    for source in sources {
        if received
            .exclude
            .iter()
            .any(|name| matches_name(source, name))
        {
            continue;
        }
        let Some((origin, identity)) = source
            .origin_identity
            .as_ref()
            .and_then(|origin| origin.machine_identity().map(|identity| (origin, identity)))
        else {
            // Owner labels are free text. Share only names in coverage metadata.
            let display_name = source
                .owner_name
                .as_ref()
                .filter(|name| !name.contains(['/', '\\']))
                .or(source.hostname.as_ref())
                .unwrap_or(&source.id);
            skipped.push(display_name.clone());
            if warned.insert(format!("facts:{}", source.id)) {
                eprintln!(
                    "semon analytics materialize: skipping received machine {} because facts.json is missing, unreadable, or lacks a valid stable machine identity; refresh it with semon push",
                    source.id
                );
            }
            continue;
        };
        let local_copy = local_identity
            .as_ref()
            .is_some_and(|local| local.matches(&identity));
        if let Some(manifest) = &manifest
            && (!local_copy
                || manifest.origin_identities.values().any(|published| {
                    published.enrollment_id.as_deref() == Some(source.id.as_str())
                }))
        {
            manifest
                .check_origin_identity(None, origin)
                .map_err(|error| error.to_string())?;
        }
        if let Some((other, _)) = seen.iter().find(|(_, other)| identity.matches(other)) {
            return Err(format!(
                "received enrollments {other} and {} represent the same machine; retry with --exclude-machine <ID> for one copy",
                source.id
            ));
        }
        seen.push((&source.id, identity));
        if local_copy {
            if warned.insert(format!("mirror:{}", source.id)) {
                eprintln!(
                    "semon analytics materialize: skipping received machine {} because its stable identity matches the local machine",
                    source.id
                );
            }
            continue;
        }
        targets.push(Target {
            options: &source.options,
            display_name: Some(
                source
                    .owner_name
                    .as_ref()
                    .or(source.hostname.as_ref())
                    .unwrap_or(&source.id)
                    .clone(),
            ),
            received: Some(source),
            identity: origin.clone(),
        });
    }
    Ok((targets, skipped))
}

fn drain_targets(
    targets: Vec<Target<'_>>,
    args: &MaterializeArgs,
    root: &Path,
    stop: &semon_push::Stop,
    started: Instant,
) -> Result<(usize, bool), String> {
    let mut targets = VecDeque::from(targets);
    let mut batches = 0;
    let mut first = true;
    while let Some(mut target) = targets.pop_front() {
        let max_wall_time = args
            .max_wall_time
            .map(|limit| limit.saturating_sub(started.elapsed()));
        if args.max_batches.is_some_and(|limit| batches >= limit.get())
            || (!first && max_wall_time == Some(Duration::ZERO))
        {
            return Ok((batches, true));
        }
        first = false;
        let index = semon_sessions::analytics_index_path(&target.options.cache);
        let machine = target.received.map_or("local", |source| source.id.as_str());
        let initialized =
            semon_sessions::analytics::initialize_shared(&index, root, || stop.is_stopped())
                .map_err(|error| format!("machine {machine}: {error}"))?;
        let namespace = initialized.binding.namespace;
        if let Some(source) = target.received {
            source
                .sync_analytics_facts()
                .map_err(|error| format!("machine {machine} facts: {error}"))?;
        } else {
            target.identity.analytics_namespace = Some(namespace.clone());
        }
        let mut config = AnalyticsWriterConfig::new(namespace, index, root);
        config.machine_display_name = target.display_name.clone();
        config.origin_identity = Some(target.identity.clone());
        config.input_budget = args.input_budget;
        // A bounded pass gives each origin one batch before returning to an
        // unfinished origin. The global budget counts only input batches.
        config.max_batches = args.max_batches.map(|_| NonZeroUsize::MIN);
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
            targets.push_back(target);
        }
    }
    Ok((batches, false))
}
