//! Framed private query channel. One caller owns each subprocess while its
//! request is in flight, and every failure discards that subprocess.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{
    Failure, MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, QueryResult, Request, WorkerRequest,
    engine::WarmEngine, process,
};

const MAX_FRAME_REQUEST: usize = MAX_REQUEST_BYTES + 4096;
const PREWARM_TIMEOUT: Duration = Duration::from_secs(55);
pub const DEFAULT_WORKERS: usize = 2;
const DEFAULT_IDLE_TTL: Duration = Duration::from_secs(300);

#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum WarmCall {
    Query(WorkerRequest),
    Prewarm { prewarm: Prewarm },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Prewarm {
    root: Option<PathBuf>,
    queries: Vec<String>,
}

pub struct WorkerPool {
    inner: Arc<PoolInner>,
    reaper: Option<JoinHandle<()>>,
}

struct PoolInner {
    state: Mutex<PoolState>,
    available: Condvar,
    worker_ready: AtomicBool,
}

struct PoolState {
    slots: Vec<Option<IdleWorker>>,
    in_use: Vec<bool>,
    closed: bool,
}

struct IdleWorker {
    worker: Worker,
    last_used: Instant,
}

struct Checkout<'a> {
    inner: &'a PoolInner,
    index: usize,
    worker: Option<Worker>,
}

impl Drop for Checkout<'_> {
    fn drop(&mut self) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.slots[self.index] = self.worker.take().map(|worker| IdleWorker {
            worker,
            last_used: Instant::now(),
        });
        state.in_use[self.index] = false;
        self.inner.available.notify_all();
    }
}

impl Default for WorkerPool {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_WORKERS)
    }
}

impl WorkerPool {
    pub fn with_capacity(capacity: usize) -> Self {
        Self::with_capacity_and_idle_ttl(capacity, DEFAULT_IDLE_TTL)
    }

    fn with_capacity_and_idle_ttl(capacity: usize, idle_ttl: Duration) -> Self {
        let capacity = capacity.clamp(1, 4);
        let inner = Arc::new(PoolInner {
            state: Mutex::new(PoolState {
                slots: (0..capacity).map(|_| None).collect(),
                in_use: vec![false; capacity],
                closed: false,
            }),
            available: Condvar::new(),
            worker_ready: AtomicBool::new(false),
        });
        let reaper = (idle_ttl > Duration::ZERO).then(|| {
            let inner = Arc::clone(&inner);
            thread::Builder::new()
                .name("semon-warm-reaper".into())
                .spawn(move || reap_idle_workers(inner, idle_ttl))
                .expect("spawn warm worker reaper")
        });
        Self { inner, reaper }
    }

    fn checkout(
        &self,
        deadline: Instant,
        preferred: Option<usize>,
    ) -> Result<Checkout<'_>, Failure> {
        let idle_slot = |state: &PoolState| match preferred {
            Some(index) => (!state.in_use[index]).then_some(index),
            None => state.in_use.iter().position(|&used| !used),
        };
        let state = self
            .inner
            .state
            .lock()
            .map_err(|_| Failure::unavailable())?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        let (mut state, _) = self
            .inner
            .available
            .wait_timeout_while(state, remaining, |state| idle_slot(state).is_none())
            .map_err(|_| Failure::unavailable())?;
        let index = idle_slot(&state).ok_or_else(|| {
            Failure::new("store_busy", "Report query workers busy", "concurrency")
        })?;
        let worker = state.slots[index].take().map(|idle| idle.worker);
        state.in_use[index] = true;
        Ok(Checkout {
            inner: &self.inner,
            index,
            worker,
        })
    }

    pub fn is_ready(&self) -> bool {
        self.inner.worker_ready.load(Ordering::Relaxed)
    }

    /// Drop every idle worker while leaving checked-out workers in use.
    pub fn retire_idle(&self) {
        let workers = {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let workers = state
                .slots
                .iter_mut()
                .filter_map(Option::take)
                .collect::<Vec<_>>();
            self.inner.available.notify_all();
            workers
        };
        drop(workers);
    }

    /// Open slot zero's DuckDB connection and optionally prepare an admitted
    /// store's report views. Call this from a background thread at startup.
    pub fn prewarm(
        &self,
        executable: &Path,
        store: Option<(&Path, Vec<String>)>,
    ) -> Result<(), Failure> {
        let deadline = Instant::now() + PREWARM_TIMEOUT;
        let mut lease = self.checkout(deadline, Some(0))?;
        if lease.worker.is_some() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(Failure::timeout());
        }
        let prewarm = match store {
            Some((root, queries)) => Prewarm {
                root: Some(root.canonicalize().map_err(|_| Failure::unavailable())?),
                queries,
            },
            None => Prewarm {
                root: None,
                queries: Vec::new(),
            },
        };
        let input = encode_call(WarmCall::Prewarm { prewarm })?;
        let worker = Worker::spawn(executable)?;
        let ack = worker.query(input, deadline)?;
        if ack.as_slice() != b"true" {
            return Err(Failure::unavailable());
        }
        lease.worker = Some(worker);
        self.inner.worker_ready.store(true, Ordering::Relaxed);
        Ok(())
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
        let input = encode_call(WarmCall::Query(wire))?;
        let mut lease = self.checkout(deadline, None)?;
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
            if bytes.len() > request.max_bytes {
                return Err(Failure::resource());
            }
            serde_json::from_slice(&bytes).map_err(|_| Failure::unavailable())
        });
        if response.is_ok() {
            lease.worker = Some(worker);
            self.inner.worker_ready.store(true, Ordering::Relaxed);
        }
        response
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.closed = true;
            self.inner.available.notify_all();
        }
        if let Some(reaper) = self.reaper.take() {
            let _ = reaper.join();
        }
        let workers = {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .slots
                .iter_mut()
                .filter_map(Option::take)
                .collect::<Vec<_>>()
        };
        drop(workers);
    }
}

fn reap_idle_workers(inner: Arc<PoolInner>, idle_ttl: Duration) {
    let mut state = inner
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        if state.closed {
            let workers = state
                .slots
                .iter_mut()
                .filter_map(Option::take)
                .collect::<Vec<_>>();
            drop(state);
            drop(workers);
            return;
        }
        let now = Instant::now();
        let expired = state
            .slots
            .iter()
            .flatten()
            .filter_map(|slot| slot.last_used.checked_add(idle_ttl))
            .filter(|&expires| expires <= now)
            .count();
        if expired > 0 {
            let workers = state
                .slots
                .iter_mut()
                .filter(|slot| {
                    slot.as_ref()
                        .is_some_and(|idle| idle.last_used.elapsed() >= idle_ttl)
                })
                .filter_map(Option::take)
                .collect::<Vec<_>>();
            drop(state);
            drop(workers);
            state = inner
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            continue;
        }
        let next_expiry = state
            .slots
            .iter()
            .flatten()
            .filter_map(|slot| slot.last_used.checked_add(idle_ttl))
            .min();
        state = if let Some(expires) = next_expiry {
            inner
                .available
                .wait_timeout(state, expires.saturating_duration_since(Instant::now()))
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0
        } else {
            inner
                .available
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
    }
}

fn encode_call(call: WarmCall) -> Result<Vec<u8>, Failure> {
    let input = serde_json::to_vec(&call).map_err(|_| Failure::unavailable())?;
    if input.len() > MAX_FRAME_REQUEST {
        return Err(Failure::resource());
    }
    Ok(input)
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
        let (spawned, child) = mpsc::channel();
        let (send, calls) = mpsc::channel::<Exchange>();
        // Linux delivers the parent-death signal when the spawning thread
        // exits. The owning I/O thread lives for the whole worker lifetime.
        let io = thread::Builder::new()
            .name("semon-query-io".into())
            .spawn(move || {
                let mut child = match command.spawn() {
                    Ok(child) => child,
                    Err(error) => {
                        let _ = spawned.send(Err(error));
                        return;
                    }
                };
                let mut stdin = child.stdin.take().expect("piped stdin");
                let mut stdout = child.stdout.take().expect("piped stdout");
                if let Err(mpsc::SendError(Ok(mut child))) = spawned.send(Ok(child)) {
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
        let bytes = output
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
            })?;
        match serde_json::from_slice::<Failure>(&bytes) {
            Ok(failure) => Err(failure),
            Err(_) => Ok(bytes),
        }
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
    loop {
        let input = match read_frame(&mut stdin, MAX_FRAME_REQUEST) {
            Ok(input) => input,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return 0,
            Err(_) => return 1,
        };
        let started = Instant::now();
        let result = (|| {
            let call = serde_json::from_slice(&input).map_err(|_| {
                Failure::new("invalid_argument", "Invalid worker request", "request")
            })?;
            match call {
                WarmCall::Prewarm { prewarm } => {
                    process::warm_cpu_limit(PREWARM_TIMEOUT.as_millis() as u64)
                        .map_err(|_| Failure::resource())?;
                    let mut initialized = WarmEngine::new(&scratch)?;
                    if let Some(root) = &prewarm.root {
                        let _slot = process::Slot::acquire(root)?;
                        initialized.prepare(
                            root,
                            &scratch,
                            prewarm.queries.iter().map(String::as_str),
                        )?;
                    }
                    engine = Some(initialized);
                    Ok::<_, Failure>(serde_json::to_vec(&true))
                }
                WarmCall::Query(wire) => {
                    wire.request.validate()?;
                    process::warm_cpu_limit(wire.request.timeout_ms)
                        .map_err(|_| Failure::resource())?;
                    let _slot = process::Slot::acquire(&wire.root)?;
                    if engine.is_none() {
                        engine = Some(WarmEngine::new(&scratch)?);
                    }
                    let result = engine.as_mut().unwrap().execute(
                        &wire.root,
                        &scratch,
                        &wire.request,
                        started,
                    )?;
                    Ok(serde_json::to_vec(&result))
                }
            }
        })();
        let (bytes, status) = match result {
            Ok(result) => (result, 0),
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
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use super::*;

    fn query_worker(
        dir: &Path,
        delay_ms: u64,
        marker: Option<&Path>,
        release: Option<&Path>,
        pid_log: Option<&Path>,
    ) -> PathBuf {
        let script = dir.join("worker");
        let marker_write = marker.map_or_else(String::new, |path| {
            format!(
                "    open({:?}, 'w').write('active')\n",
                path.to_str().unwrap()
            )
        });
        let release_wait = release.map_or_else(String::new, |path| {
            format!(
                "    while not __import__('os').path.exists({:?}): time.sleep(0.005)\n",
                path.to_str().unwrap()
            )
        });
        let pid_write = pid_log.map_or_else(String::new, |path| {
            format!(
                "    open({:?}, 'a').write(str(__import__('os').getpid()) + '\\n')\n",
                path.to_str().unwrap()
            )
        });
        fs::write(
            &script,
            format!(
                "#!/usr/bin/python3\nimport json,struct,sys,time\nwhile True:\n    h=sys.stdin.buffer.read(4)\n    if not h: break\n    n=struct.unpack('<I',h)[0]\n    sys.stdin.buffer.read(n)\n{marker_write}{pid_write}{release_wait}    time.sleep({})\n    b=json.dumps({{'asi_schema_version':1,'snapshot':'','columns':[],'rows':[],'row_count':0,'truncated':False,'elapsed_ms':0,'data_notice':''}}).encode()\n    sys.stdout.buffer.write(struct.pack('<I',len(b))+b)\n    sys.stdout.buffer.flush()\n",
                delay_ms as f64 / 1000.0,
            ),
        )
        .unwrap();
        fs::set_permissions(&script, PermissionsExt::from_mode(0o700)).unwrap();
        script
    }

    fn wait_for_slot(pool: &WorkerPool, present: bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let state = pool.inner.state.lock().unwrap();
            let matches = state.slots[0].is_some() == present;
            drop(state);
            if matches {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "worker slot did not reach expected state"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn run_query(
        pool: &WorkerPool,
        executable: &Path,
        root: &Path,
    ) -> Result<QueryResult, Failure> {
        pool.run(executable, root, &Request::new("SELECT 1"))
    }

    #[test]
    fn idle_worker_is_reaped_without_an_incoming_query() {
        let dir = tempfile::tempdir().unwrap();
        let executable = query_worker(dir.path(), 0, None, None, None);
        let root = tempfile::tempdir().unwrap();
        let pool = WorkerPool::with_capacity_and_idle_ttl(1, Duration::from_millis(40));
        run_query(&pool, &executable, root.path()).unwrap();
        assert!(pool.is_ready());
        wait_for_slot(&pool, false);
        assert!(pool.is_ready());
    }

    #[test]
    fn query_after_idle_reap_spawns_a_fresh_worker() {
        let dir = tempfile::tempdir().unwrap();
        let pid_log = dir.path().join("pids");
        let executable = query_worker(dir.path(), 0, None, None, Some(&pid_log));
        let root = tempfile::tempdir().unwrap();
        let pool = WorkerPool::with_capacity_and_idle_ttl(1, Duration::from_millis(40));
        run_query(&pool, &executable, root.path()).unwrap();
        wait_for_slot(&pool, false);
        assert_eq!(
            run_query(&pool, &executable, root.path())
                .unwrap()
                .row_count,
            0
        );
        let pids = fs::read_to_string(pid_log).unwrap();
        let pids: Vec<_> = pids.lines().collect();
        assert_eq!(pids.len(), 2);
        assert_ne!(pids[0], pids[1]);
    }

    #[test]
    fn retiring_idle_worker_keeps_ready_state_and_allows_fresh_query() {
        let dir = tempfile::tempdir().unwrap();
        let executable = query_worker(dir.path(), 0, None, None, None);
        let root = tempfile::tempdir().unwrap();
        let pool = WorkerPool::with_capacity_and_idle_ttl(1, Duration::from_secs(30));

        run_query(&pool, &executable, root.path()).unwrap();
        wait_for_slot(&pool, true);
        pool.retire_idle();

        assert!(pool.is_ready());
        assert!(pool.inner.state.lock().unwrap().slots[0].is_none());
        assert_eq!(
            run_query(&pool, &executable, root.path())
                .unwrap()
                .row_count,
            0
        );
        wait_for_slot(&pool, true);
    }

    #[test]
    fn in_flight_query_is_not_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("active");
        let release = dir.path().join("release");
        let executable = query_worker(dir.path(), 0, Some(&marker), Some(&release), None);
        let root = tempfile::tempdir().unwrap();
        let pool = WorkerPool::with_capacity_and_idle_ttl(1, Duration::from_millis(35));
        thread::scope(|scope| {
            let (send, receive) = mpsc::channel();
            let pool_ref = &pool;
            let exe_ref = &executable;
            let root_path = root.path();
            scope.spawn(move || {
                send.send(run_query(pool_ref, exe_ref, root_path)).unwrap();
            });
            let deadline = Instant::now() + Duration::from_secs(2);
            while !marker.exists() {
                assert!(Instant::now() < deadline, "worker did not begin query");
                thread::sleep(Duration::from_millis(5));
            }
            thread::sleep(Duration::from_millis(80));
            assert!(pool.inner.state.lock().unwrap().slots[0].is_none());
            fs::write(&release, "release").unwrap();
            let result = receive
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .unwrap();
            assert_eq!(result.row_count, 0);
        });
    }

    #[test]
    fn dropping_pool_joins_reaper_and_releases_idle_worker() {
        let dir = tempfile::tempdir().unwrap();
        let executable = query_worker(dir.path(), 0, None, None, None);
        let root = tempfile::tempdir().unwrap();
        let pool = WorkerPool::with_capacity_and_idle_ttl(1, Duration::from_secs(30));
        run_query(&pool, &executable, root.path()).unwrap();
        wait_for_slot(&pool, true);
        let started = Instant::now();
        drop(pool);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn prewarm_requires_a_framed_ack_before_reporting_ready() {
        let pool = WorkerPool::default();
        assert!(!pool.is_ready());
        assert!(pool.prewarm(Path::new("/bin/false"), None).is_err());
        assert!(!pool.is_ready());

        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("worker");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '\\004\\000\\000\\000true'\nexec /bin/sleep 60\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, PermissionsExt::from_mode(0o700)).unwrap();
        pool.prewarm(&script, None).unwrap();
        assert!(pool.is_ready());
        let lease = pool.checkout(Instant::now(), Some(0)).unwrap();
        assert!(lease.worker.is_some());
        assert!(pool.is_ready());
    }

    #[test]
    fn single_worker_query_waits_for_prewarm_slot_or_returns_store_busy() {
        let pool = WorkerPool::with_capacity(1);
        let root = tempfile::tempdir().unwrap();
        let run = |request: &Request| pool.run(Path::new("/bin/false"), root.path(), request);
        let deadline = Instant::now() + Duration::from_secs(5);
        let first = pool.checkout(deadline, Some(0)).unwrap();
        let mut request = Request::new("SELECT 1");
        request.timeout_ms = 25;
        let failure = run(&request).unwrap_err();
        assert_eq!(failure.error.code, "store_busy");
        assert_eq!(failure.error.detail, "concurrency");
        request.timeout_ms = 5_000;
        let (send, receive) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                send.send(run(&request)).unwrap();
            });
            assert!(matches!(
                receive.recv_timeout(Duration::from_millis(25)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            drop(first);
            let failure = receive
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap_err();
            assert_eq!(failure.error.code, "store_unavailable");
        });
    }

    #[test]
    fn third_checkout_waits_for_a_slot() {
        let pool = WorkerPool::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        let _first = pool.checkout(deadline, None).unwrap();
        let second = pool.checkout(deadline, None).unwrap();
        let (send, receive) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                send.send(pool.checkout(deadline, None).map(|lease| lease.index))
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
        let _first = pool.checkout(deadline, None).unwrap();
        let _second = pool.checkout(deadline, None).unwrap();
        let failure = pool.checkout(deadline, None).err().unwrap();
        assert!(Instant::now() >= deadline);
        assert_eq!(failure.error.code, "store_busy");
        assert_eq!(failure.error.detail, "concurrency");
    }

    #[test]
    fn unwinding_checkout_releases_a_slot_and_wakes_a_waiter() {
        let pool = WorkerPool::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        let _first = pool.checkout(deadline, None).unwrap();
        let second = pool.checkout(deadline, None).unwrap();
        let (send, receive) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                let lease = pool.checkout(deadline, None).unwrap();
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
