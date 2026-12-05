//! Framed private query channel. One caller owns each subprocess while its
//! request is in flight, and every failure discards that subprocess.

use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, TryLockError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::{
    Failure, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, QueryResult, Request, WorkerRequest,
    engine::WarmEngine, process,
};

const MAX_FRAME_REQUEST: usize = MAX_REQUEST_BYTES + 4096;

#[derive(Default)]
pub struct WorkerPool {
    workers: [Mutex<Option<Worker>>; 2],
}

impl WorkerPool {
    pub fn run(
        &self,
        executable: &Path,
        root: &Path,
        request: &Request,
    ) -> Result<QueryResult, Failure> {
        let started = Instant::now();
        request.validate()?;
        let deadline = started + Duration::from_millis(request.timeout_ms);
        let wire = WorkerRequest {
            root: root.canonicalize().map_err(|_| Failure::unavailable())?,
            request: request.clone(),
        };
        let input = serde_json::to_vec(&wire).map_err(|_| Failure::unavailable())?;
        if input.len() > MAX_FRAME_REQUEST {
            return Err(Failure::resource());
        }
        let mut lease = None;
        for worker in &self.workers {
            match worker.try_lock() {
                Ok(worker) => {
                    lease = Some(worker);
                    break;
                }
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Poisoned(_)) => return Err(Failure::unavailable()),
            }
        }
        let mut lease = lease.ok_or_else(|| {
            Failure::new(
                "store_busy",
                "Two report queries already running",
                "concurrency",
            )
        })?;
        if lease.is_none() {
            *lease = Some(Worker::spawn(executable)?);
        }
        let response = lease
            .as_ref()
            .unwrap()
            .query(input, deadline)
            .and_then(|bytes| {
                if let Ok(failure) = serde_json::from_slice::<Failure>(&bytes) {
                    return Err(failure);
                }
                if bytes.len() > request.max_bytes {
                    return Err(Failure::resource());
                }
                serde_json::from_slice(&bytes).map_err(|_| Failure::unavailable())
            });
        if response.is_err() {
            *lease = None;
        }
        response
    }
}

type Exchange = (Vec<u8>, mpsc::Sender<io::Result<Vec<u8>>>);

struct Worker {
    child: Child,
    io: Option<(mpsc::Sender<Exchange>, JoinHandle<()>)>,
    _scratch: tempfile::TempDir,
}

impl Worker {
    fn spawn(executable: &Path) -> Result<Self, Failure> {
        let scratch = tempfile::tempdir().map_err(|_| Failure::unavailable())?;
        let mut command = Command::new(executable);
        command
            .args(["asi", "query-worker", "--warm"])
            .env_clear()
            .env("TMPDIR", scratch.path())
            .current_dir(scratch.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        process::configure_warm(&mut command);
        let (ready, child) = mpsc::channel();
        let (send, calls) = mpsc::channel::<Exchange>();
        // Linux delivers the parent-death signal when the spawning thread
        // exits. The owning I/O thread lives for the whole worker lifetime.
        let io = thread::Builder::new()
            .name("semon-query-io".into())
            .spawn(move || {
                let mut child = match command.spawn() {
                    Ok(child) => child,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                let mut stdin = child.stdin.take().expect("piped stdin");
                let mut stdout = child.stdout.take().expect("piped stdout");
                if let Err(mpsc::SendError(Ok(mut child))) = ready.send(Ok(child)) {
                    process::kill(&mut child);
                    let _ = child.wait();
                    return;
                }
                for (input, reply) in calls {
                    let output = write_frame(&mut stdin, &input)
                        .and_then(|()| read_frame(&mut stdout, MAX_RESPONSE_BYTES));
                    let broken = output.is_err();
                    let _ = reply.send(output);
                    if broken {
                        break;
                    }
                }
            })
            .map_err(|_| Failure::unavailable())?;
        let child = child
            .recv()
            .map_err(|_| Failure::unavailable())?
            .map_err(|_| Failure::unavailable())?;
        Ok(Self {
            child,
            io: Some((send, io)),
            _scratch: scratch,
        })
    }

    fn query(&self, input: Vec<u8>, deadline: Instant) -> Result<Vec<u8>, Failure> {
        let (send, receive) = mpsc::channel();
        self.io
            .as_ref()
            .unwrap()
            .0
            .send((input, send))
            .map_err(|_| Failure::unavailable())?;
        let output = receive.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        if Instant::now() >= deadline {
            return Err(Failure::timeout());
        }
        output
            .map_err(|error| match error {
                mpsc::RecvTimeoutError::Timeout => Failure::timeout(),
                mpsc::RecvTimeoutError::Disconnected => Failure::unavailable(),
            })?
            .map_err(|error| {
                if error.kind() == io::ErrorKind::InvalidData {
                    Failure::resource()
                } else {
                    Failure::unavailable()
                }
            })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        process::kill(&mut self.child);
        let _ = self.child.wait();
        if let Some((send, io)) = self.io.take() {
            drop(send);
            let _ = io.join();
        }
    }
}

fn write_frame(writer: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(bytes)?;
    writer.flush()
}

fn read_frame(reader: &mut impl Read, max: usize) -> io::Result<Vec<u8>> {
    let mut length = [0; 4];
    reader.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    if length > max || length == 0 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}

pub fn warm_worker_stdio() -> i32 {
    let mut stdin = io::stdin().lock();
    let mut stdout = io::stdout().lock();
    let scratch = std::env::temp_dir();
    let mut engine = None;
    let mut root = None;
    loop {
        let input = match read_frame(&mut stdin, MAX_FRAME_REQUEST) {
            Ok(input) => input,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return 0,
            Err(_) => return 1,
        };
        let started = Instant::now();
        let result = (|| {
            let wire: WorkerRequest = serde_json::from_slice(&input).map_err(|_| {
                Failure::new("invalid_argument", "Invalid worker request", "request")
            })?;
            wire.request.validate()?;
            process::warm_cpu_limit(wire.request.timeout_ms).map_err(|_| Failure::resource())?;
            let _slot = process::Slot::acquire(&wire.root)?;
            if root.as_ref() != Some(&wire.root) {
                engine = Some(WarmEngine::new(&wire.root, &scratch)?);
                root = Some(wire.root);
            }
            engine
                .as_mut()
                .unwrap()
                .execute(&scratch, &wire.request, started)
        })();
        let (bytes, status) = match result {
            Ok(result) => (serde_json::to_vec(&result), 0),
            Err(error) => (serde_json::to_vec(&error), 1),
        };
        match bytes {
            Ok(bytes)
                if bytes.len() <= MAX_RESPONSE_BYTES
                    && write_frame(&mut stdout, &bytes).is_ok() => {}
            _ => return 1,
        }
        if status != 0 {
            return status;
        }
    }
}
