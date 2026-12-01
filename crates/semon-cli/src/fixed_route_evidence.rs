use std::{
    io::{self, Read},
    path::{Path, PathBuf},
};

use semon_sessions::fixed_gateway_pricing::{self, Candidate};

pub(super) struct Args {
    cache: PathBuf,
    map: PathBuf,
    credential: PathBuf,
}

pub(super) fn parse(mut args: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut cache = semon_sessions::Options::default().cache;
    let (mut map, mut credential) = (None, None);
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or_else(|| format!("{arg} requires a path"));
        match arg.as_str() {
            "--cache" => cache = value()?.into(),
            "--magpie-map" => map = Some(value()?.into()),
            "--magpie-credential-file" => credential = Some(value()?.into()),
            _ => return Err("unexpected fixed-route evidence argument".into()),
        }
    }
    Ok(Args {
        cache,
        map: map.ok_or("--magpie-map requires the reviewed deployment map")?,
        credential: credential
            .ok_or("--magpie-credential-file requires a read-only credential reference")?,
    })
}

pub(super) fn run(args: Args) -> Result<(), String> {
    const REQUEST_LIMIT: usize = 8 * 1024 * 1024;
    let mut bytes = Vec::new();
    io::stdin()
        .take(REQUEST_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "could not read fixed-route evidence request")?;
    if bytes.len() > REQUEST_LIMIT {
        return Err("fixed-route evidence request too large; use a shorter time window".into());
    }
    let mut request: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| "invalid fixed-route evidence request")?;
    let candidates: Vec<Option<Candidate>> =
        serde_json::from_value(request["candidates"].take())
            .map_err(|_| "invalid fixed-route evidence candidates")?;
    if candidates.len() > 10_000 {
        return Err("fixed-route evidence request has too many candidates".into());
    }
    let snapshot = request["snapshot"]
        .as_str()
        .ok_or("missing ASI snapshot identifier")?;
    let (index, root, _, namespace) =
        super::analytics_store_paths(&args.cache, "fixed-route evidence")?;
    super::admit_coverage_store(&index, &root)?;
    let checkpoint = require_snapshot(&root, snapshot, &namespace)?;
    let result = fixed_gateway_pricing::qualify(
        &index,
        &namespace,
        &checkpoint,
        &args.map,
        &args.credential,
        &candidates,
    )
    .map_err(|error| error.to_string())?;
    serde_json::to_writer(io::stdout().lock(), &result)
        .map_err(|_| "could not write fixed-route evidence response".to_owned())
}

fn require_snapshot(root: &Path, snapshot: &str, namespace: &str) -> Result<String, String> {
    let manifest = semon_asi::read_manifest(root)
        .map_err(|_| "cannot read published ASI manifest")?
        .ok_or("no published ASI snapshot")?;
    if manifest.origin_incarnations.len() != 1
        || !manifest.origin_incarnations.contains_key(namespace)
    {
        return Err("fixed-route evidence requires one origin-local ASI snapshot".into());
    }
    if manifest.generation.to_string() != snapshot {
        return Err("ASI publication advanced; rerun the requested-route report".into());
    }
    manifest
        .checkpoints
        .get(namespace)
        .cloned()
        .ok_or_else(|| "ASI snapshot has no native checkpoint".into())
}
