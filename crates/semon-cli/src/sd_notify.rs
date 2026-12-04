//! Systemd notifications driven by the materializer's own progress.

use std::sync::Arc;

#[cfg(unix)]
use std::{
    os::unix::{ffi::OsStrExt, net::UnixDatagram},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

#[derive(Clone)]
pub(crate) struct Notifier {
    #[cfg(unix)]
    inner: Arc<NotifierInner>,
}

#[cfg(unix)]
struct NotifierInner {
    socket: Option<(UnixDatagram, PathBuf)>,
    interval: Duration,
    started: Instant,
    last_ping_ms: AtomicU64,
}

#[cfg(unix)]
impl NotifierInner {
    fn new(socket: Option<(UnixDatagram, PathBuf)>, interval: Duration) -> Self {
        Self {
            socket,
            interval,
            started: Instant::now(),
            last_ping_ms: AtomicU64::new(u64::MAX),
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
}

impl Notifier {
    pub(crate) fn new() -> Self {
        #[cfg(unix)]
        {
            let socket = std::env::var_os("NOTIFY_SOCKET").and_then(|path| {
                let socket = UnixDatagram::unbound().ok()?;
                socket.set_nonblocking(true).ok()?;
                Some((socket, PathBuf::from(path)))
            });
            let watchdog_usec = std::env::var("WATCHDOG_USEC")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|usec| *usec > 0);
            let interval = watchdog_usec.map_or(Duration::from_secs(15), |usec| {
                Duration::from_micros(usec / 3).min(Duration::from_secs(15))
            });
            Self {
                inner: Arc::new(NotifierInner::new(socket, interval)),
            }
        }
        #[cfg(not(unix))]
        Self {}
    }

    pub(crate) fn ready(&self, status: &str) {
        self.send(&format!("READY=1\nSTATUS={status}"));
    }

    pub(crate) fn ticker(&self, status: impl Into<String>) -> Arc<dyn Fn() + Send + Sync> {
        let notifier = self.clone();
        let status = status.into();
        Arc::new(move || notifier.watchdog(&status))
    }

    pub(crate) fn watchdog(&self, status: &str) {
        #[cfg(unix)]
        {
            let now = self.inner.elapsed_ms();
            let previous = self.inner.last_ping_ms.load(Ordering::Relaxed);
            if previous != u64::MAX
                && (now <= previous || now - previous < self.inner.interval.as_millis() as u64)
            {
                return;
            }
            if self
                .inner
                .last_ping_ms
                .compare_exchange(previous, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
            {
                return;
            }
        }
        self.send(&format!("WATCHDOG=1\nSTATUS={status}"));
    }

    pub(crate) fn watchdog_force(&self, status: &str) {
        #[cfg(unix)]
        self.inner
            .last_ping_ms
            .store(self.inner.elapsed_ms(), Ordering::Relaxed);
        self.send(&format!("WATCHDOG=1\nSTATUS={status}"));
    }

    pub(crate) fn stopping(&self) {
        self.send("STOPPING=1");
    }

    #[cfg(unix)]
    fn send(&self, message: &str) {
        let Some((socket, path)) = &self.inner.socket else {
            return;
        };
        if let Some(name) = path.as_os_str().as_bytes().strip_prefix(b"@") {
            #[cfg(target_os = "linux")]
            {
                use std::os::{linux::net::SocketAddrExt, unix::net::SocketAddr};
                if let Ok(address) = SocketAddr::from_abstract_name(name) {
                    let _ = socket.send_to_addr(message.as_bytes(), &address);
                }
            }
            #[cfg(not(target_os = "linux"))]
            let _ = name;
        } else {
            let _ = socket.send_to(message.as_bytes(), path);
        }
    }

    #[cfg(not(unix))]
    fn send(&self, _: &str) {}
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn sends_ready_watchdog_and_stopping_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify");
        let receiver = UnixDatagram::bind(&path).unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let notifier = Notifier {
            inner: Arc::new(NotifierInner::new(
                Some((UnixDatagram::unbound().unwrap(), path)),
                Duration::from_secs(30),
            )),
        };
        let tick = notifier.ticker("idle");
        notifier.ready("ready");
        tick();
        tick();
        notifier.watchdog_force("working");
        tick();
        notifier.stopping();

        let mut bytes = [0; 128];
        for expected in [
            "READY=1\nSTATUS=ready",
            "WATCHDOG=1\nSTATUS=idle",
            "WATCHDOG=1\nSTATUS=working",
            "STOPPING=1",
        ] {
            let len = receiver.recv(&mut bytes).unwrap();
            assert_eq!(&bytes[..len], expected.as_bytes());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sends_to_linux_abstract_socket() {
        use std::os::{linux::net::SocketAddrExt, unix::net::SocketAddr};

        let name = format!("semon-notify-test-{}", std::process::id());
        let address = SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let receiver = UnixDatagram::bind_addr(&address).unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let notifier = Notifier {
            inner: Arc::new(NotifierInner::new(
                Some((UnixDatagram::unbound().unwrap(), format!("@{name}").into())),
                Duration::from_secs(30),
            )),
        };
        notifier.ready("ready");
        let mut bytes = [0; 128];
        let len = receiver.recv(&mut bytes).unwrap();
        assert_eq!(&bytes[..len], b"READY=1\nSTATUS=ready");
    }
}
