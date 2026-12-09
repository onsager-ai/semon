use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};

use super::Failure;

/// Lock files deliberately remain: unlinking a locked inode breaks cross-process
/// admission. Locks are released by the kernel on exit, including SIGKILL.
pub(super) struct Slot {
    file: File,
}

impl Slot {
    pub(super) fn acquire(root: &Path) -> Result<Self, Failure> {
        for index in 0..4 {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(root.join("analytics").join(format!("query-{index}.lock")))
                .map_err(|_| Failure::unavailable())?;
            // SAFETY: file owns the valid descriptor throughout the lock lifetime.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Self { file });
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(Failure::unavailable());
            }
        }
        Err(Failure::new(
            "store_busy",
            "Four queries already running for this store",
            "concurrency",
        ))
    }
}

pub(super) fn configure(command: &mut Command, timeout_ms: u64, slot: &Slot) {
    configure_child(command, Some((slot.file.as_raw_fd(), timeout_ms)));
}

pub(super) fn configure_warm(command: &mut Command) {
    configure_child(command, None);
}

fn configure_child(command: &mut Command, cold: Option<(i32, u64)>) {
    #[cfg(target_os = "linux")]
    let parent_pid = std::process::id() as libc::pid_t;
    // SAFETY: the closure only makes libc syscalls after fork. For cold queries
    // the caller keeps the slot alive until exec, and only the child clears CLOEXEC.
    unsafe {
        command.pre_exec(move || {
            #[cfg(target_os = "linux")]
            parent_death_signal(parent_pid)?;
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if let Some((lock_fd, timeout_ms)) = cold {
                let flags = libc::fcntl(lock_fd, libc::F_GETFD);
                if flags == -1
                    || libc::fcntl(lock_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1
                {
                    return Err(std::io::Error::last_os_error());
                }
                limits(timeout_ms)
            } else {
                memory_limit()
            }
        });
    }
}

#[cfg(target_os = "linux")]
fn parent_death_signal(parent_pid: libc::pid_t) -> std::io::Result<()> {
    // SAFETY: register before checking the parent so death on either side of
    // prctl is covered. _exit avoids unwinding/allocating in the forked child.
    unsafe {
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::getppid() != parent_pid {
            libc::_exit(1);
        }
    }
    Ok(())
}

pub(super) fn kill(child: &mut Child) {
    // SAFETY: configure puts this child in a private process group before exec.
    // Kill the group while its leader remains our unreaped child, preventing PID
    // reuse and closing pipes held by any helper in the same group.
    unsafe {
        libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
    }
    let _ = child.kill();
}

fn memory_limit() -> std::io::Result<()> {
    let address_space = libc::rlimit {
        rlim_cur: 2 * 1024 * 1024 * 1024,
        rlim_max: 2 * 1024 * 1024 * 1024,
    };
    // SAFETY: the pointer refers to an initialized limit.
    if unsafe { libc::setrlimit(libc::RLIMIT_AS, &address_space) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

pub(super) fn limits(timeout_ms: u64) -> std::io::Result<()> {
    memory_limit()?;
    let seconds = timeout_ms.div_ceil(1000) + 1;
    cpu_limit(seconds as libc::rlim_t, (seconds + 1) as libc::rlim_t)
}

/// RLIMIT_CPU counts CPU since exec. Move its soft limit forward by the
/// per-request allowance while preserving any inherited hard ceiling.
pub(super) fn warm_cpu_limit(timeout_ms: u64) -> std::io::Result<()> {
    // SAFETY: getrusage and getrlimit initialize their output structs on success.
    let (used, hard) = unsafe {
        let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
        let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
        if libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) != 0
            || libc::getrlimit(libc::RLIMIT_CPU, limit.as_mut_ptr()) != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        (usage.assume_init(), limit.assume_init().rlim_max)
    };
    let elapsed_ms = (used.ru_utime.tv_sec as u64 + used.ru_stime.tv_sec as u64) * 1000
        + (used.ru_utime.tv_usec as u64 + used.ru_stime.tv_usec as u64) / 1000;
    let seconds = (elapsed_ms + timeout_ms).div_ceil(1000) + 1;
    cpu_limit((seconds as libc::rlim_t).min(hard), hard)
}

fn cpu_limit(soft: libc::rlim_t, hard: libc::rlim_t) -> std::io::Result<()> {
    let cpu = libc::rlimit {
        rlim_cur: soft,
        rlim_max: hard,
    };
    // SAFETY: the pointer refers to an initialized limit.
    if unsafe { libc::setrlimit(libc::RLIMIT_CPU, &cpu) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
