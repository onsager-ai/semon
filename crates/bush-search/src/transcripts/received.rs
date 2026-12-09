//! Read the published generation marker written by semon-push's receiver.
//! A missing or mismatched marker leaves the input unavailable. The raw file
//! can already contain new bytes while the receiver is publishing its marker.

use std::{
    io,
    io::{Read, Seek, SeekFrom},
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use semon_sessions::{
    open_read_only_input,
    received_generation::{HEAD_BYTES, head_sha256, is_generation},
    sealed::LogFile,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{Carrier, Pacer, Stamp};

#[derive(Deserialize)]
struct Marker {
    identity: FileIdentity,
    generation: String,
    length: u64,
    head_sha256: String,
}

#[derive(Deserialize)]
struct FileIdentity {
    len: u64,
    mtime_ns: Option<i128>,
    dev: u64,
    ino: u64,
}

pub(super) struct Watermark {
    pub generation: String,
    pub received_at: SystemTime,
}

pub(super) fn watermark(
    machine: &Path,
    carrier: &Carrier,
    stamp: &Stamp,
    log: &mut LogFile,
    pacer: &mut Pacer<impl FnMut(Duration) -> io::Result<()>>,
) -> io::Result<Watermark> {
    let target = format!("{}/{}", carrier.root.as_str(), carrier.relative);
    let name = format!("{}.json", hex::encode(Sha256::digest(target)));
    let file = open_read_only_input(&machine.join("sync-generations").join(name))?;
    let received_at = file.metadata()?.modified()?;
    let mut encoded = Vec::new();
    file.take(1025).read_to_end(&mut encoded)?;
    let invalid =
        || io::Error::other("received transcript does not match its published generation");
    if encoded.len() > 1024 {
        return Err(invalid());
    }
    let marker: Marker = serde_json::from_slice(&encoded).map_err(|_| invalid())?;
    if !is_generation(&marker.generation)
        || marker.length != stamp.size
        || marker.identity.len != stamp.size
        || marker.identity.dev != stamp.dev
        || marker.identity.ino != stamp.ino
        || marker.identity.mtime_ns != stamp.modified.and_then(epoch_ns)
    {
        return Err(invalid());
    }
    log.seek(SeekFrom::Start(0))?;
    let mut head = vec![0; stamp.size.min(HEAD_BYTES as u64) as usize];
    pacer.read(log, &mut head)?;
    if marker.head_sha256 != head_sha256(&head) {
        return Err(invalid());
    }
    Ok(Watermark {
        generation: marker.generation,
        received_at,
    })
}

fn epoch_ns(time: SystemTime) -> Option<i128> {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i128::try_from(duration.as_nanos()).ok(),
        Err(error) => i128::try_from(error.duration().as_nanos())
            .ok()
            .map(|ns| -ns),
    }
}
