//! Systemd notifications driven by the materializer's own progress.

#[cfg(unix)]
use std::{
    os::unix::{ffi::OsStrExt, net::UnixDatagram},
    path::PathBuf,
    time::{Duration, Instant},
};

pub(crate) struct Notifier {
    #[cfg(unix)]
    socket: Option<(UnixDatagram, PathBuf)>,
    #[cfg(unix)]
    interval: Duration,
    #[cfg(unix)]
    last_ping: Option<Instant>,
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
            Self {
                socket,
                interval: watchdog_usec.map_or(Duration::from_secs(30), |usec| {
                    Duration::from_micros(usec / 3).min(Duration::from_secs(30))
                }),
                last_ping: None,
            }
        }
        #[cfg(not(unix))]
        Self {}
    }

    pub(crate) fn ready(&self, status: &str) {
        self.send(&format!("READY=1\nSTATUS={status}"));
    }

    pub(crate) fn watchdog(&mut self, status: &str) {
        #[cfg(unix)]
        if self
            .last_ping
            .is_some_and(|last| last.elapsed() < self.interval)
        {
            return;
        }
        self.watchdog_force(status);
    }

    pub(crate) fn watchdog_force(&mut self, status: &str) {
        #[cfg(unix)]
        {
            self.last_ping = Some(Instant::now());
        }
        self.send(&format!("WATCHDOG=1\nSTATUS={status}"));
    }

    pub(crate) fn stopping(&self) {
        self.send("STOPPING=1");
    }

    #[cfg(unix)]
    fn send(&self, message: &str) {
        let Some((socket, path)) = &self.socket else {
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
        let mut notifier = Notifier {
            socket: Some((UnixDatagram::unbound().unwrap(), path)),
            interval: Duration::from_secs(30),
            last_ping: None,
        };
        notifier.ready("ready");
        notifier.watchdog("idle");
        notifier.watchdog("rate limited");
        notifier.watchdog_force("working");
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
            socket: Some((UnixDatagram::unbound().unwrap(), format!("@{name}").into())),
            interval: Duration::from_secs(30),
            last_ping: None,
        };
        notifier.ready("ready");
        let mut bytes = [0; 128];
        let len = receiver.recv(&mut bytes).unwrap();
        assert_eq!(&bytes[..len], b"READY=1\nSTATUS=ready");
    }
}
