// Unless explicitly stated otherwise all files in this repository are licensed under the MIT License.
// This product includes software developed at Datadog (https://www.datadoghq.com/) Copyright 2026-Present Datadog, Inc.

//! The worker's system calls, and the only unsafe code of the module: `waitid` without
//! reaping, the process-group kill, `poll`, `fcntl`, the `SIGPIPE` disposition, the
//! `pre_exec` hook that sets the parent-death signal and `access`.
//!
//! Every function here is called by the thread that owns the worker's `Child`. That
//! thread is also the only one that reaps it, so "the child is unreaped" is a fact of
//! program order there, not of a lock.

use std::{
    io,
    os::{
        fd::{
            AsRawFd,
            RawFd,
        },
        unix::process::CommandExt,
    },
    process::Command,
    time::Duration,
};

use super::Exit;

/// Whether this process may execute `path`: `access(X_OK)`, as execvp checks.
#[cfg(feature = "coverage")]
pub(super) fn executable(path: &std::path::Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a NUL-terminated string that outlives the call.
    unsafe { libc::access(path.as_ptr(), libc::X_OK) == 0 }
}

/// How `pid` exited, if it did, **without reaping it**: `waitid(WEXITED | WNOHANG |
/// WNOWAIT)`. The child stays a zombie, so its pid, which is also its process-group id,
/// cannot be reused until [`std::process::Child::wait`] reaps it.
pub(super) fn exited(pid: u32) -> io::Result<Option<Exit>> {
    loop {
        // Zeroed, so that "no child has changed state" reads as `si_pid == 0`, as
        // waitid(2) asks for portable code.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        let r = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) };
        if r == -1 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        // SAFETY: waitid filled `info` for a SIGCHLD-style report (or left it zeroed).
        let (who, status) = unsafe { (info.si_pid(), info.si_status()) };
        if who == 0 {
            return Ok(None);
        }
        return Ok(Some(match info.si_code {
            libc::CLD_EXITED => Exit::Code(status),
            libc::CLD_KILLED => Exit::Signal { number: status, core_dumped: false },
            libc::CLD_DUMPED => Exit::Signal { number: status, core_dumped: true },
            _ => Exit::Unknown,
        }));
    }
}

/// `SIGKILL` to the process group `pgid`. The caller guarantees that a process of that
/// group (the driver: its leader, whose pid is `pgid`) is its own unreaped child, so the
/// number names that group and no other.
pub(super) fn kill_group(pgid: u32) {
    // ESRCH (an empty group) is the only expected error, and changes nothing.
    let _ = unsafe { libc::kill(-(pgid as libc::pid_t), libc::SIGKILL) };
}

/// Readiness of one descriptor, as `poll` reports it.
#[derive(Clone, Copy, Default)]
pub(super) struct Ready {
    /// Data to read, or end of file, or an error to read.
    pub(super) read: bool,
    /// Room to write, or a reader that is gone.
    pub(super) write: bool,
}

/// Wait up to `timeout` for any of `fds` (`(fd, want_write)`) to be ready. EINTR is a
/// spurious wakeup: the caller loops anyway.
pub(super) fn poll(fds: &[(RawFd, bool)], timeout: Duration) -> io::Result<Vec<Ready>> {
    let mut polled: Vec<libc::pollfd> = fds
        .iter()
        .map(|&(fd, write)| {
            let events = if write { libc::POLLOUT } else { libc::POLLIN };
            libc::pollfd { fd, events, revents: 0 }
        })
        .collect();
    let millis = timeout.as_millis().clamp(0, i32::MAX as u128) as libc::c_int;
    let r = unsafe { libc::poll(polled.as_mut_ptr(), polled.len() as libc::nfds_t, millis) };
    if r == -1 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
        return Ok(vec![Ready::default(); fds.len()]);
    }
    let done = libc::POLLHUP | libc::POLLERR | libc::POLLNVAL;
    Ok(polled
        .iter()
        .map(|p| {
            Ready {
                read: p.revents & (libc::POLLIN | done) != 0,
                write: p.revents & (libc::POLLOUT | done) != 0,
            }
        })
        .collect())
}

/// Make our end of a pipe non-blocking. The child's end is another open file
/// description, so its mode is unchanged.
pub(super) fn set_nonblocking(fd: &impl AsRawFd) -> io::Result<()> {
    let fd = fd.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Whether `SIGPIPE` has its default action (terminate) in this process. A write to a
/// worker that died would then kill the test process. Rust's runtime ignores `SIGPIPE`
/// before `main`, so this is false unless the binary opted out.
pub(super) fn sigpipe_is_default() -> bool {
    let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::sigaction(libc::SIGPIPE, std::ptr::null(), &mut current) };
    r == 0 && current.sa_sigaction == libc::SIG_DFL
}

/// Whether the kernel reaps this process's children by itself (`SIGCHLD` ignored, or
/// `SA_NOCLDWAIT`): then a worker's exit status is lost, and its pid is not held for the
/// group kill.
pub(super) fn children_reaped_automatically() -> bool {
    let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
    let r = unsafe { libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut current) };
    r == 0 && (current.sa_sigaction == libc::SIG_IGN || current.sa_flags & libc::SA_NOCLDWAIT != 0)
}

/// Have the child die with `SIGKILL` when the thread that spawns it exits (Linux's
/// parent-death signal), and refuse to start if that thread's process is already gone.
pub(super) fn die_with_parent(command: &mut Command) {
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: the hook runs in the forked child before exec, and calls only
    // async-signal-safe functions (prctl, getppid); it allocates nothing, since an
    // io::Error from a raw OS code holds no heap memory.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            // The parent may have died before the prctl: then the signal never comes.
            if libc::getppid() != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
}

/// The name of signal `number`, for the common ones.
pub(super) fn signal_name(number: i32) -> Option<&'static str> {
    Some(match number {
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGFPE => "SIGFPE",
        libc::SIGILL => "SIGILL",
        libc::SIGKILL => "SIGKILL",
        libc::SIGTERM => "SIGTERM",
        libc::SIGINT => "SIGINT",
        libc::SIGHUP => "SIGHUP",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGTRAP => "SIGTRAP",
        libc::SIGSYS => "SIGSYS",
        libc::SIGXCPU => "SIGXCPU",
        libc::SIGXFSZ => "SIGXFSZ",
        libc::SIGUSR1 => "SIGUSR1",
        libc::SIGUSR2 => "SIGUSR2",
        libc::SIGALRM => "SIGALRM",
        _ => return None,
    })
}

/// The signal numbers that get a failure site of their own.
pub(super) const SEGV: i32 = libc::SIGSEGV;
pub(super) const ABRT: i32 = libc::SIGABRT;
pub(super) const BUS: i32 = libc::SIGBUS;
pub(super) const FPE: i32 = libc::SIGFPE;
pub(super) const ILL: i32 = libc::SIGILL;

/// Read the regular file at `names` (path components, each a plain name) below the
/// directory `root`, without following a symbolic link at any of them: each directory
/// is opened relative to the one before with `O_NOFOLLOW | O_DIRECTORY`, and the file
/// with `O_NOFOLLOW | O_NONBLOCK` (so a FIFO cannot hang the open), then checked to be
/// a regular file. At most `max` bytes are read; `None` for a longer file, or one that
/// cannot be opened so.
#[cfg(feature = "coverage-model")]
pub(super) fn read_beneath(
    root: &std::path::Path,
    names: &[&std::ffi::OsStr],
    max: u64,
) -> Option<Vec<u8>> {
    use std::{
        ffi::CString,
        io::Read,
        os::{
            fd::{
                FromRawFd,
                OwnedFd,
            },
            unix::ffi::OsStrExt,
        },
    };
    let (last, dirs) = names.split_last()?;
    let cstring = |bytes: &[u8]| CString::new(bytes).ok();
    let root = cstring(root.as_os_str().as_bytes())?;
    let dir_flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    // SAFETY: a NUL-terminated path; the descriptor is owned at once.
    let fd = unsafe { libc::open(root.as_ptr(), dir_flags) };
    if fd < 0 {
        return None;
    }
    let mut dir = unsafe { OwnedFd::from_raw_fd(fd) };
    for name in dirs {
        let name = cstring(name.as_bytes())?;
        // SAFETY: `dir` is an open directory and `name` NUL-terminated.
        let fd =
            unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), dir_flags | libc::O_NOFOLLOW) };
        if fd < 0 {
            return None;
        }
        dir = unsafe { OwnedFd::from_raw_fd(fd) };
    }
    let name = cstring(last.as_bytes())?;
    let file_flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: as above.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), file_flags) };
    if fd < 0 {
        return None;
    }
    let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1)).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= max).then_some(bytes)
}
