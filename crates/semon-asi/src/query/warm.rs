//! Framed private query channel. One caller owns each subprocess while its
//! request is in flight, and every failure discards that subprocess.

use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::{
    Failure, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, QueryResult, Request, WorkerRequest,
    engine::WarmEngine, process,
};

const MAX_FRAME_REQUEST: usize = MAX_REQUEST_BYTES + 4096;
pub const DEFAULT_WORKERS: usize = 2;

pub struct WorkerPool {
    state: Mutex<PoolState>,
    available: Condvar,
}

struct PoolState {
    slots: Vec<Option<Worker>>,
    in_use: Vec<bool>,
}

struct Checkout<'a> {
    pool: &'a WorkerPool,
    index: usize,
    worker: Option<Worker>,
}

impl Drop for Checkout<'_> {
    fn drop(&mut self) {
        let mut state = self
            .pool
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.slots[self.index] = self.worker.take();
        state.in_use[self.index] = false;
        self.pool.available.notify_one();
    }
}

impl Default for WorkerPool {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_WORKERS)
    }
}

impl WorkerPool {
    pub fn with_capacity(capacity: usize) -> Self {
        let capacity = capacity.clamp(1, 4);
        Self {
            state: Mutex::new(PoolState {
                slots: (0..capacity).map(|_| None).collect(),
                in_use: vec![false; capacity],
            }),
            available: Condvar::new(),
        }
    }

    fn checkout(&self, deadline: Instant) -> Result<Checkout<'_>, Failure> {
        let state = self.state.lock().map_err(|_| Failure::unavailable())?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        let (mut state, _) = self
            .available
            .wait_timeout_while(state, remaining, |state| {
                state.in_use.iter().all(|&used| used)
            })
            .map_err(|_| Failure::unavailable())?;
        let index = state.in_use.iter().position(|&used| !used).ok_or_else(|| {
            Failure::new("store_busy", "Report query workers busy", "concurrency")
        })?;
        let worker = state.slots[index].take();
        state.in_use[index] = true;
        Ok(Checkout {
            pool: self,
            index,
            worker,
        })
    }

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
        let mut lease = self.checkout(deadline)?;
        if Instant::now() >= deadline {
            return Err(Failure::timeout());
        }
        // Keep the worker outside the lease until a successful response so an
        // error or unwind drops it before the slot becomes available again.
        let worker = match lease.worker.take() {
            Some(worker) => worker,
            None => Worker::spawn(executable)?,
        };
        let response = worker.query(input, deadline).and_then(|bytes| {
            if let Ok(failure) = serde_json::from_slice::<Failure>(&bytes) {
                return Err(failure);
            }
            if bytes.len() > request.max_bytes {
                return Err(Failure::resource());
            }
            serde_json::from_slice(&bytes).map_err(|_| Failure::unavailable())
        });
        if response.is_ok() {
            lease.worker = Some(worker);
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

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use super::*;

    #[test]
    fn single_worker_checkout_waits_for_slot_zero_or_returns_store_busy() {
        let pool = WorkerPool::with_capacity(1);
        let deadline = Instant::now() + Duration::from_secs(5);
        let first = pool.checkout(deadline).unwrap();
        let busy_at = Instant::now() + Duration::from_millis(25);
        let failure = pool.checkout(busy_at).err().unwrap();
        assert!(Instant::now() >= busy_at);
        assert_eq!(failure.error.code, "store_busy");
        assert_eq!(failure.error.detail, "concurrency");
        let (send, receive) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                send.send(pool.checkout(deadline).map(|lease| lease.index))
                    .unwrap();
            });
            assert!(matches!(
                receive.recv_timeout(Duration::from_millis(25)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            drop(first);
            assert_eq!(
                receive
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap(),
                0
            );
        });
    }

    #[test]
    fn third_checkout_waits_for_a_slot() {
        let pool = WorkerPool::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        let _first = pool.checkout(deadline).unwrap();
        let second = pool.checkout(deadline).unwrap();
        let (send, receive) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                send.send(pool.checkout(deadline).map(|lease| lease.index))
                    .unwrap();
            });
            assert!(matches!(
                receive.recv_timeout(Duration::from_millis(25)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            let index = second.index;
            drop(second);
            assert_eq!(
                receive
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .unwrap(),
                index
            );
        });
    }

    #[test]
    fn third_checkout_returns_store_busy_at_the_deadline() {
        let pool = WorkerPool::default();
        let deadline = Instant::now() + Duration::from_millis(25);
        let _first = pool.checkout(deadline).unwrap();
        let _second = pool.checkout(deadline).unwrap();
        let failure = pool.checkout(deadline).err().unwrap();
        assert!(Instant::now() >= deadline);
        assert_eq!(failure.error.code, "store_busy");
        assert_eq!(failure.error.detail, "concurrency");
    }

    #[test]
    fn unwinding_checkout_releases_a_slot_and_wakes_a_waiter() {
        let pool = WorkerPool::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        let _first = pool.checkout(deadline).unwrap();
        let second = pool.checkout(deadline).unwrap();
        let (send, receive) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                let lease = pool.checkout(deadline).unwrap();
                assert!(lease.worker.is_none());
                send.send(lease.index).unwrap();
            });
            assert!(matches!(
                receive.recv_timeout(Duration::from_millis(25)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            let index = second.index;
            let failure = catch_unwind(AssertUnwindSafe(move || {
                let _lease = second;
                panic!("worker failed");
            }));
            assert!(failure.is_err());
            assert_eq!(receive.recv_timeout(Duration::from_secs(5)).unwrap(), index);
        });
    }
}
