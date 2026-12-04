//! Logical reads of immutable native Zstandard rollouts.
use std::{
    cell::Cell,
    collections::HashMap,
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom, Take},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
};

use crate::events::Stat;
use zstd::stream::read::Decoder;

const MAX_BYTES: u64 = 1 << 30;
const MAX_LINE: usize = 32 << 20;
const MAX_WINDOW_LOG: u32 = 27;
const MAX_OBSERVATIONS: usize = 4096;
const BUFFER: usize = 64 << 10;

thread_local! {
    static DECODE_BYTES: Cell<Option<usize>> = const { Cell::new(None) };
}

/// Bound all native rollout decoding in one transcript request, including
/// cold stat validation and scans to reach a requested block.
pub(crate) struct DecodeBudget(std::marker::PhantomData<std::rc::Rc<()>>);

impl DecodeBudget {
    pub(crate) fn enter(bytes: usize) -> Option<Self> {
        DECODE_BYTES.get().is_none().then(|| {
            DECODE_BYTES.set(Some(bytes));
            Self(std::marker::PhantomData)
        })
    }

    #[cfg(feature = "postgres")]
    pub(crate) fn remaining(&self) -> usize {
        DECODE_BYTES.get().expect("active decode budget")
    }
}

impl Drop for DecodeBudget {
    fn drop(&mut self) {
        DECODE_BYTES.set(None);
    }
}

#[derive(Debug)]
struct DecodeBudgetExceeded;

impl std::fmt::Display for DecodeBudgetExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("compressed rollout exceeds the request's decoded byte budget")
    }
}

impl std::error::Error for DecodeBudgetExceeded {}

fn budget_error() -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, DecodeBudgetExceeded)
}

pub(crate) fn decode_budget_exceeded(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|cause| cause.is::<DecodeBudgetExceeded>())
}

// Cache observations only for an exact physical revision with a change token.
// Keeping decode failures prevents repeated work on unchanged corrupt files.
static OBSERVATIONS: LazyLock<Mutex<HashMap<PathBuf, Observation>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone)]
struct Observation {
    physical: Stat,
    length: Result<u64, Arc<io::Error>>,
}

type Stream = Decoder<'static, BufReader<Take<File>>>;

pub(super) struct Compressed {
    stream: Stream,
    physical: Stat,
    length: u64,
    position: u64,
    line: usize,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn decoder(file: &File, physical: Stat) -> io::Result<Stream> {
    let mut input = file.try_clone()?;
    input.seek(SeekFrom::Start(0))?;
    let mut stream = Decoder::new(input.take(physical.size))?;
    stream.window_log_max(MAX_WINDOW_LOG)?;
    Ok(stream)
}

impl Compressed {
    pub(super) fn open(path: &Path, file: &File) -> io::Result<Self> {
        let physical = Stat::from_metadata(&file.metadata()?)?;
        if physical.size == 0 || physical.size > MAX_BYTES {
            return Err(invalid(
                "compressed rollout encoded size is outside the supported range",
            ));
        }
        let known = OBSERVATIONS.lock().ok().and_then(|observations| {
            observations
                .get(path)
                .filter(|seen| physical.changed_ns.is_some() && physical == seen.physical)
                .cloned()
        });
        let mut log = Self {
            stream: decoder(file, physical)?,
            physical,
            length: MAX_BYTES + 1,
            position: 0,
            line: 0,
        };
        log.length = if let Some(known) = known {
            known
                .length
                .map_err(|error| io::Error::new(error.kind(), error))?
        } else {
            // Read through the last frame before exposing a source. This also
            // detects a truncated frame after an otherwise valid JSONL prefix.
            let verified = log.verify_stream();
            log.logical_stat(Stat::from_metadata(&file.metadata()?)?)?;
            if physical.changed_ns.is_some()
                && let Ok(mut observations) = OBSERVATIONS.lock()
                && !verified
                    .as_ref()
                    .is_err_and(|error| error.kind() != io::ErrorKind::InvalidData)
            {
                if observations.len() >= MAX_OBSERVATIONS {
                    observations.clear();
                }
                observations.insert(
                    path.to_owned(),
                    Observation {
                        physical,
                        length: verified.clone(),
                    },
                );
            }
            let length = verified.map_err(|error| {
                if decode_budget_exceeded(&error) {
                    budget_error()
                } else {
                    io::Error::new(error.kind(), error)
                }
            })?;
            log.rewind(file)?;
            length
        };
        Ok(log)
    }

    fn verify_stream(&mut self) -> Result<u64, Arc<io::Error>> {
        let mut buffer = [0; BUFFER];
        while self.read_next(&mut buffer)? != 0 {
            if self.position > MAX_BYTES {
                return Err(invalid("compressed rollout exceeds the decoded size limit").into());
            }
        }
        Ok(self.position)
    }

    pub(super) fn logical_stat(&self, physical: Stat) -> io::Result<Stat> {
        if physical != self.physical {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "compressed rollout changed during read",
            ));
        }
        Ok(Stat {
            size: self.length,
            ..self.physical
        })
    }

    pub(super) fn len(&self) -> u64 {
        self.length
    }

    fn rewind(&mut self, file: &File) -> io::Result<()> {
        self.stream = decoder(file, self.physical)?;
        self.position = 0;
        self.line = 0;
        Ok(())
    }

    fn read_next(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        crate::selected_read::checkpoint("compressed_rollout")?;
        let max = (self.length - self.position).min(buffer.len().min(BUFFER) as u64) as usize;
        let max = match DECODE_BYTES.get() {
            Some(0) if max != 0 => return Err(budget_error()),
            Some(left) => max.min(left),
            None => max,
        };
        let count = self.stream.read(&mut buffer[..max]).map_err(|error| {
            if error.raw_os_error().is_none()
                && matches!(
                    error.kind(),
                    io::ErrorKind::Other | io::ErrorKind::UnexpectedEof
                )
            {
                io::Error::new(io::ErrorKind::InvalidData, error)
            } else {
                error
            }
        })?;
        DECODE_BYTES.set(DECODE_BYTES.get().map(|left| left - count));
        for line in buffer[..count].split_inclusive(|byte| *byte == b'\n') {
            self.line += line.len();
            if self.line > MAX_LINE {
                return Err(invalid(
                    "compressed rollout contains an oversized JSONL record",
                ));
            }
            if line.ends_with(b"\n") {
                self.line = 0;
            }
        }
        self.position += count as u64;
        Ok(count)
    }

    pub(super) fn read_at(&mut self, file: &File, at: u64, buffer: &mut [u8]) -> io::Result<usize> {
        if at >= self.length {
            return Ok(0);
        }
        let start = if at < self.position { 0 } else { self.position };
        let skipped = at - start;
        let read = (self.length - at).min(buffer.len().min(BUFFER) as u64);
        if DECODE_BYTES
            .get()
            .is_some_and(|left| skipped + read > left as u64)
        {
            return Err(budget_error());
        }
        if at < self.position {
            self.rewind(file)?;
        }
        if at > self.position {
            let mut skipped = [0; BUFFER];
            while self.position < at {
                let max = (at - self.position).min(BUFFER as u64) as usize;
                if self.read_next(&mut skipped[..max])? == 0 {
                    return Err(invalid(
                        "compressed rollout ended before the indexed offset",
                    ));
                }
            }
        }
        self.read_next(buffer)
    }
}
