//! Native analytics publication over local and enrolled receiver sources.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs,
    io::{self, Read},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use semon_asi::store::{MachineIdentity, OriginIdentity, WriterLock};
use semon_asi::{Clock, SystemClock};
use semon_push::{receiver::MAX_BODY_BYTES, wire::T3TelemetryPush};
use semon_sessions::analytics_writer::{RetirementDeadline, RetirementSchedule};
use semon_sessions::{
    AnalyticsWriterConfig, Options, ReceivedAnalyticsSource, ReceivedMachines,
    WarehouseAnalyticsInput,
};

use crate::{MaterializeArgs, drain_warehouse, interrupt, publish_materialization};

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
    if let Some(path) = &args.t3_db {
        return materialize_received_t3(path, received, &options, &root, &machines, args.lock_wait);
    }

    let stop = semon_push::Stop::new();
    if args.watch {
        interrupt::stop_on_signal(&stop);
    }
    let result = (|| {
        let mut warned = BTreeSet::new();
        let mut last_status = None;
        // Each target gets a new writer, but they all publish to the same store.
        let retirement = args
            .watch
            .then(|| RetirementDeadline::new(SystemClock.now_ms()));
        loop {
            let started = Instant::now();
            let sources = machines
                .analytics_sources()
                .map_err(|error| format!("--machines {}: {error}", machines.dir().display()))?;
            let (targets, mut skipped) =
                targets_for_pass(&sources, &received, &options, &root, &mut warned)?;
            let (batches, more_work, last_served) = drain_targets(
                targets,
                DrainOptions {
                    args: &args,
                    root: &root,
                    stop: &stop,
                    started,
                    retirement: retirement.as_ref(),
                },
                &mut skipped,
                &mut warned,
            )?;
            retire_received_if_due(&root, &stop, retirement.as_ref());
            {
                let lock =
                    WriterLock::acquire_with_wait(&root, args.lock_wait).map_err(|error| {
                        if matches!(error, semon_asi::Error::WriterBusy) {
                            semon_sessions::analytics::Error {
                                kind: semon_sessions::analytics::ErrorKind::WriterBusy,
                                stage: semon_sessions::analytics::Stage::Ownership,
                            }
                            .to_string()
                        } else {
                            error.to_string()
                        }
                    })?;
                let write_metadata = |lock: &WriterLock| {
                    if let Some(key) = last_served {
                        lock.write_received_rotation(key)
                            .map_err(|error| format!("writing received rotation: {error}"))?;
                    }
                    lock.write_received_status(&skipped)
                        .map_err(|error| format!("writing received-status.json: {error}"))
                };
                let time_left = || {
                    !stop.is_stopped()
                        && args
                            .max_wall_time
                            .is_none_or(|limit| started.elapsed() < limit)
                };
                // Retire before writing receiver metadata so it can use the
                // freed space, even when no origin was selected.
                if !args.watch
                    && time_left()
                    && semon_asi::read_manifest(&root)
                        .map_err(|error| error.to_string())?
                        .is_some()
                {
                    let mut store = semon_asi::Store::open_with_lock(lock, semon_asi::SystemClock)
                        .map_err(|error| format!("analytics writer refused: {error}"))?;
                    if time_left() {
                        store
                            .retire()
                            .map_err(|error| format!("analytics retirement: {error}"))?;
                    }
                    write_metadata(store.writer_lock())?;
                    if time_left() {
                        store
                            .compact(&semon_asi::CompactionPolicy::default())
                            .map_err(|error| format!("analytics compaction: {error}"))?;
                    }
                } else {
                    write_metadata(&lock)?;
                }
            }
            let status = (batches, more_work, skipped);
            if last_status.as_ref() != Some(&status) {
                let progress = if more_work {
                    format!("partial batches={batches} more_work=true")
                } else if batches > 0 {
                    format!("complete batches={batches} more_work=false")
                } else {
                    "idle more_work=false".to_owned()
                };
                let skipped = &status.2;
                let names = if skipped.is_empty() {
                    String::new()
                } else {
                    let labels: Vec<_> = skipped.iter().map(|(_, label)| label.as_str()).collect();
                    format!(" ({})", labels.join(", "))
                };
                println!(
                    "analytics materialized: store={} status={progress} skipped={}{names}",
                    root.display(),
                    skipped.len()
                );
                last_status = Some(status);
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

fn retire_received_if_due(
    root: &Path,
    stop: &semon_push::Stop,
    retirement: Option<&RetirementDeadline>,
) {
    if let Some(deadline) = retirement
        && !stop.is_stopped()
        && deadline.is_due(SystemClock.now_ms())
    {
        if let Err(error) = retire_received_store(root) {
            eprintln!("analytics retirement: {error}");
        }
        deadline.advance(SystemClock.now_ms());
    }
}

fn retire_received_store(root: &Path) -> semon_asi::Result<()> {
    let lock = WriterLock::acquire(root)?;
    if semon_asi::read_manifest(root)?.is_some() {
        let mut store = semon_asi::Store::open_with_lock(lock, semon_asi::SystemClock)?;
        store.retire()?;
    }
    Ok(())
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

#[derive(Clone)]
struct Target<'a> {
    options: &'a Options,
    display_name: Option<String>,
    received: Option<&'a ReceivedAnalyticsSource>,
    identity: OriginIdentity,
}

impl<'a> Target<'a> {
    fn key(&self) -> &'a str {
        self.received.map_or("local", |source| source.id.as_str())
    }
}

type SkippedReceived = Vec<(String, String)>;

fn materialize_received_t3(
    local_db: &Path,
    received: ReceivedArgs,
    local: &Options,
    root: &Path,
    machines: &ReceivedMachines,
    lock_wait: Duration,
) -> Result<(), String> {
    let sources = machines
        .analytics_sources()
        .map_err(|error| format!("--machines {}: {error}", machines.dir().display()))?;
    let mut warned = BTreeSet::new();
    let no_local = received.no_local;
    // Check local identity for mirrors even if local publication is disabled.
    let received = ReceivedArgs {
        no_local: false,
        ..received
    };
    let (targets, mut skipped) = targets_for_pass(&sources, &received, local, root, &mut warned)?;
    let local_hostname = semon_sessions::observed_local_hostname(local);
    let local_key = local_hostname.as_deref().unwrap_or("localhost");
    let mut label_counts = BTreeMap::from([(local_key, 1)]);
    for source in targets.iter().filter_map(|target| target.received) {
        *label_counts
            .entry(received_display_label(source))
            .or_default() += 1;
    }
    for mut target in targets {
        let key = target.key();
        let snapshot = if let Some(source) = target.received {
            let label = received_display_label(source);
            if label_counts[label] > 1 {
                skip_received(
                    source,
                    "its display label is shared by another T3 source",
                    &mut skipped,
                    &mut warned,
                );
                continue;
            }
            match read_received_t3(source) {
                Ok(Some(payload)) => Some((label, payload.snapshot)),
                Ok(None) => continue,
                Err(error) => {
                    skip_received(
                        source,
                        &format!("invalid T3 telemetry: {error}"),
                        &mut skipped,
                        &mut warned,
                    );
                    continue;
                }
            }
        } else if no_local {
            continue;
        } else {
            None
        };

        let index = semon_sessions::analytics_index_path(&target.options.cache);
        let initialized =
            semon_sessions::analytics::initialize_shared(&index, root, lock_wait, || false)
                .map_err(|error| format!("machine {key}: {error}"))?;
        let namespace = initialized.binding.namespace;
        if let Some(source) = target.received {
            if let Some(manifest) =
                semon_asi::read_manifest(root).map_err(|error| error.to_string())?
                && let Err(error) =
                    manifest.check_origin_identity(Some(&namespace), &target.identity)
            {
                skip_received(source, &error.to_string(), &mut skipped, &mut warned);
                continue;
            }
        } else {
            target.identity.analytics_namespace = Some(namespace.clone());
        }
        let mut config = AnalyticsWriterConfig::new(namespace, index, root);
        config.origin_identity = Some(target.identity);
        let generation = match snapshot {
            Some((label, snapshot)) => initialized
                .owner
                .materialize_t3_snapshot(&config, label, snapshot),
            None => initialized.owner.materialize_t3(&config, local, local_db),
        }
        .map_err(|error| format!("machine {key}: {error}"))?;
        println!("T3 telemetry materialized: machine={key} generation={generation}");
    }
    Ok(())
}

#[cfg(feature = "asi-query")]
pub(crate) fn received_report_snapshots(
    machines: &Path,
    cache: &Path,
    manifest: &semon_asi::Manifest,
) -> Result<Vec<(String, semon_asi::projection::t3::Snapshot)>, String> {
    let local = Options {
        cache: cache.to_owned(),
        ..Options::default()
    };
    let machines = ReceivedMachines::new(machines, &local);
    let sources = machines
        .analytics_sources()
        .map_err(|error| error.to_string())?;
    let args = ReceivedArgs {
        dir: machines.dir().to_owned(),
        no_local: false,
        exclude: vec![],
    };
    let (targets, _) = targets_for_manifest(
        &sources,
        &args,
        &local,
        Some(manifest),
        &mut BTreeSet::new(),
    )?;
    let mut counts = BTreeMap::new();
    let sources: Vec<_> = targets
        .iter()
        .filter_map(|target| target.received)
        .map(|source| {
            let host = crate::analytics_t3_snapshots::normalize(received_display_label(source));
            *counts.entry(host.clone()).or_insert(0) += 1;
            (host, source)
        })
        .collect();
    let local_host = crate::analytics_t3_snapshots::local_host();
    Ok(sources
        .into_iter()
        .filter(|(host, _)| host != &local_host && counts[host] == 1)
        .filter_map(|(host, source)| Some((host, read_received_t3(source).ok()??.snapshot)))
        .collect())
}

fn read_received_t3(source: &ReceivedAnalyticsSource) -> Result<Option<T3TelemetryPush>, String> {
    let path = source.t3_telemetry_path();
    let file = match semon_sessions::open_read_only_input(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    if file.metadata().map_err(|error| error.to_string())?.len() > MAX_BODY_BYTES as u64 {
        return Err("file exceeds 6 MiB".into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_BODY_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() > MAX_BODY_BYTES {
        return Err("file exceeds 6 MiB".into());
    }
    let payload: T3TelemetryPush =
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    payload.validate()?;
    Ok(Some(payload))
}

fn received_display_label(source: &ReceivedAnalyticsSource) -> &str {
    source
        .owner_name
        .as_deref()
        .or(source.hostname.as_deref())
        .unwrap_or(&source.id)
}

fn skip_received(
    source: &ReceivedAnalyticsSource,
    reason: &str,
    skipped: &mut SkippedReceived,
    warned: &mut BTreeSet<String>,
) {
    let raw = received_display_label(source);
    let label = if raw.contains(['/', '\\']) {
        "unknown"
    } else {
        raw
    };
    skipped.push((source.id.clone(), label.to_owned()));
    if warned.insert(format!("{}:{reason}", source.id)) {
        eprintln!(
            "semon analytics materialize: skipping received machine {} because {reason}",
            source.id
        );
    }
}

fn targets_for_pass<'a>(
    sources: &'a [ReceivedAnalyticsSource],
    received: &ReceivedArgs,
    local: &'a Options,
    root: &Path,
    warned: &mut BTreeSet<String>,
) -> Result<(Vec<Target<'a>>, SkippedReceived), String> {
    let manifest =
        semon_sessions::analytics::qualify_shared(root).map_err(|error| error.to_string())?;
    targets_for_manifest(sources, received, local, manifest.as_ref(), warned)
}

fn targets_for_manifest<'a>(
    sources: &'a [ReceivedAnalyticsSource],
    received: &ReceivedArgs,
    local: &'a Options,
    manifest: Option<&semon_asi::Manifest>,
    warned: &mut BTreeSet<String>,
) -> Result<(Vec<Target<'a>>, SkippedReceived), String> {
    let local_origin =
        (!received.no_local).then(|| semon_sessions::local_analytics_identity(local));
    let local_identity = local_origin
        .as_ref()
        .and_then(OriginIdentity::machine_identity);
    let local_namespace = local_origin
        .as_ref()
        .and_then(|origin| origin.analytics_namespace.clone());
    let mut targets = Vec::new();
    let mut skipped = SkippedReceived::default();
    if let Some(identity) = local_origin {
        if let Some(manifest) = manifest {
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
    let mut mirrors = Vec::new();
    let mut candidates = Vec::new();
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
            skip_received(
                source,
                "facts.json is missing, unreadable, or lacks a valid stable machine identity; refresh it with semon push",
                &mut skipped,
                warned,
            );
            continue;
        };
        let published = manifest.is_some_and(|manifest| {
            manifest
                .origin_identities
                .values()
                .any(|published| published.enrollment_id.as_deref() == Some(source.id.as_str()))
        });
        let local_claim = local_identity
            .as_ref()
            .is_some_and(|local| local.matches(&identity));
        let host_id_conflict = local_identity
            .as_ref()
            .is_some_and(|local| local.host_conflicts(&identity));
        let local_mirror = !published && local_claim && !host_id_conflict;
        if let Some(manifest) = manifest {
            let check = if local_mirror {
                manifest.check_local_mirror_identity(local_namespace.as_deref(), origin)
            } else {
                manifest.check_origin_identity(None, origin)
            };
            if let Err(error) = check {
                skip_received(source, &error.to_string(), &mut skipped, warned);
                continue;
            }
        }
        if local_claim && !local_mirror {
            skip_received(
                source,
                "its stable identity conflicts with the local machine",
                &mut skipped,
                warned,
            );
            continue;
        }
        if local_mirror {
            mirrors.push((source, identity));
            continue;
        }
        let target = Target {
            options: &source.options,
            display_name: Some(received_display_label(source).to_owned()),
            received: Some(source),
            identity: origin.clone(),
        };
        if published {
            targets.push(target);
        } else {
            candidates.push((source, identity, target));
        }
    }
    // A published target may have gained an identifier since the last manifest.
    // Refuse its unpublished duplicates before they can block other claimants.
    let mut conflicts_with_published =
        |source: &ReceivedAnalyticsSource, identity: &MachineIdentity| {
            let Some(target) = targets.iter().find(|target| {
                target.received.is_some()
                    && target
                        .identity
                        .machine_identity()
                        .is_some_and(|published| identity.matches(&published))
            }) else {
                return false;
            };
            skip_received(
                source,
                &format!(
                    "enrollment {} already owns a published origin with that stable machine identity",
                    target.key()
                ),
                &mut skipped,
                warned,
            );
            true
        };
    mirrors.retain(|(source, identity)| !conflicts_with_published(source, identity));
    candidates.retain(|(source, identity, _)| !conflicts_with_published(source, identity));

    // Cross-check the remaining unpublished enrollments. Either
    // claimant could be a clone, so refuse both until the operator excludes one.
    for (source, identity) in &mirrors {
        if let Some((other, ..)) = candidates.iter().find(|(other, other_identity, _)| {
            other.id != source.id && identity.matches(other_identity)
        }) {
            skip_received(
                source,
                &format!(
                    "enrollment {} claims the same stable machine identity; retry with --exclude-machine <ID> for one copy",
                    other.id
                ),
                &mut skipped,
                warned,
            );
        } else if warned.insert(format!("mirror:{}", source.id)) {
            eprintln!(
                "semon analytics materialize: skipping received machine {} because its stable identity matches the local machine",
                source.id
            );
        }
    }
    for (source, identity, target) in &candidates {
        if let Some((other, ..)) = candidates.iter().find(|(other, other_identity, _)| {
            other.id != source.id && identity.matches(other_identity)
        }) {
            skip_received(
                source,
                &format!(
                    "enrollment {} claims the same stable machine identity; retry with --exclude-machine <ID> for one copy",
                    other.id
                ),
                &mut skipped,
                warned,
            );
            continue;
        }
        if let Some((other, _)) = mirrors.iter().find(|(other, other_identity)| {
            other.id != source.id && identity.matches(other_identity)
        }) {
            skip_received(
                source,
                &format!(
                    "enrollment {} claims the same stable machine identity; retry with --exclude-machine <ID> for one copy",
                    other.id
                ),
                &mut skipped,
                warned,
            );
            continue;
        }
        targets.push(target.clone());
    }
    Ok((targets, skipped))
}

struct DrainOptions<'a> {
    args: &'a MaterializeArgs,
    root: &'a Path,
    stop: &'a semon_push::Stop,
    started: Instant,
    retirement: Option<&'a RetirementDeadline>,
}

fn drain_targets<'a>(
    mut targets: Vec<Target<'a>>,
    options: DrainOptions<'_>,
    skipped: &mut SkippedReceived,
    warned: &mut BTreeSet<String>,
) -> Result<(usize, bool, Option<&'a str>), String> {
    let DrainOptions {
        args,
        root,
        stop,
        started,
        retirement,
    } = options;
    let rotate = targets.len() > 1 && (args.max_batches.is_some() || args.max_wall_time.is_some());
    if rotate {
        targets.sort_unstable_by_key(Target::key);
        if let Some(last_served) = semon_asi::store::read_received_rotation(root)
            .map_err(|error| format!("reading received rotation: {error}"))?
        {
            let next = targets.partition_point(|target| target.key() <= last_served.as_str());
            targets.rotate_left(next);
        }
    }
    let mut targets = VecDeque::from(targets);
    let mut repricing = VecDeque::new();
    let mut batches = 0;
    let mut first = true;
    let mut last_served = None;
    let mut live_only = true;
    loop {
        if targets.is_empty() {
            if repricing.is_empty() {
                break;
            }
            live_only = false;
            targets = std::mem::take(&mut repricing);
        }
        let mut target = targets.pop_front().expect("nonempty phase queue");
        retire_received_if_due(root, stop, retirement);
        let max_wall_time = args
            .max_wall_time
            .map(|limit| limit.saturating_sub(started.elapsed()));
        if args.max_batches.is_some_and(|limit| batches >= limit.get())
            || (!first && max_wall_time == Some(Duration::ZERO))
        {
            return Ok((batches, true, last_served));
        }
        first = false;
        let index = semon_sessions::analytics_index_path(&target.options.cache);
        let machine = target.key();
        let initialized =
            semon_sessions::analytics::initialize_shared(&index, root, args.lock_wait, || {
                stop.is_stopped()
            })
            .map_err(|error| format!("machine {machine}: {error}"))?;
        let namespace = initialized.binding.namespace;
        if let Some(source) = target.received {
            // The preflight snapshot may predate another writer's publication.
            // Check again with exclusive ownership before syncing facts.
            if let Some(manifest) =
                semon_asi::read_manifest(root).map_err(|error| error.to_string())?
                && let Err(error) =
                    manifest.check_origin_identity(Some(&namespace), &target.identity)
            {
                skip_received(source, &error.to_string(), skipped, warned);
                continue;
            }
            source
                .sync_analytics_facts()
                .map_err(|error| format!("machine {machine} facts: {error}"))?;
        } else {
            target.identity.analytics_namespace = Some(namespace.clone());
        }
        let mut config = AnalyticsWriterConfig::new(namespace.clone(), index, root);
        config.storage_namespace = machine.to_owned();
        config.machine_display_name = target.display_name.clone();
        config.origin_identity = Some(target.identity.clone());
        config.input_budget = args.input_budget;
        config.live_only = live_only;
        // A bounded pass gives each origin one batch before returning to an
        // unfinished origin. The global budget counts only input batches.
        config.max_batches = args.max_batches.map(|_| NonZeroUsize::MIN);
        config.max_wall_time = args
            .max_wall_time
            .map(|limit| limit.saturating_sub(started.elapsed()));
        if let Some(deadline) = retirement {
            config.retirement = RetirementSchedule::ReceiverWatch(deadline.clone());
        } else {
            config.interval = Duration::ZERO;
            config.retirement = RetirementSchedule::BeforeCompaction;
        }
        let writer = initialized
            .owner
            .start_warehouse(config, target.options.clone())?;
        let result = if live_only {
            drain_warehouse(&writer, target.options, machine, stop)
        } else {
            publish_materialization(&writer, stop)
        };
        let committed = writer.committed_batches();
        batches += committed;
        writer.stop_and_join();
        if result
            .map_err(|error| format!("machine {machine}: {error}"))?
            .is_some()
        {
            targets.push_back(target);
        } else if live_only
            && let Some(manifest) =
                semon_asi::read_manifest(root).map_err(|error| error.to_string())?
            && let Some(checkpoint) = manifest.checkpoints.get(&namespace)
            && WarehouseAnalyticsInput::repricing_pending(checkpoint)
                .map_err(|error| format!("machine {machine} checkpoint: {error}"))?
        {
            repricing.push_back(target);
        }
        if rotate {
            last_served = Some(machine);
        }
    }
    Ok((batches, false, None))
}
