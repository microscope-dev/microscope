//! Safe POSIX helpers for `backend::macos` backed by `nix` and `rustix` (zero `unsafe`).

#![allow(dead_code)]

use std::io;
use std::net::SocketAddr;
use std::ops::Range;
use std::os::fd::{AsRawFd as _, BorrowedFd, OwnedFd};
use std::path::Path;
use std::time::Duration;

use nix::errno::Errno;
use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};
use nix::sys::resource::{UsageWho, getrusage};
use nix::sys::signal::{Signal as NixSignal, kill};
use nix::sys::socket::{
    AddressFamily, SockFlag, SockType, SockaddrIn, SockaddrIn6, connect, getsockopt, socket,
    sockopt::SocketError,
};
use nix::sys::stat::Mode;
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::{AccessFlags, Pid, SysconfVar, Whence, access, lseek, mkfifo, sysconf};

#[must_use]
pub fn page_size() -> usize {
    sysconf(SysconfVar::PAGE_SIZE)
        .ok()
        .flatten()
        .and_then(|v| usize::try_from(v).ok())
        .filter(|&v| v > 0)
        .unwrap_or(16384)
}

#[must_use]
pub fn effective_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

#[must_use]
pub fn hostname() -> Option<String> {
    nix::unistd::gethostname()
        .ok()
        .and_then(|s| s.into_string().ok())
        .filter(|s| !s.is_empty())
}

pub fn mkfifo_0600(path: &Path) -> io::Result<()> {
    mkfifo(path, Mode::from_bits_truncate(0o600)).map_err(io::Error::from)
}

#[must_use]
pub fn access_executable(path: &Path) -> bool {
    access(path, AccessFlags::X_OK).is_ok()
}

pub fn sparse_file_holes(file: &std::fs::File, len: u64) -> Vec<Range<u64>> {
    let seek = |offset: u64, whence: Whence| -> Option<u64> {
        let off = i64::try_from(offset).ok()?;
        lseek(file, off, whence)
            .ok()
            .and_then(|pos| u64::try_from(pos).ok())
    };
    let mut holes = Vec::new();
    let mut offset = 0;
    while offset < len {
        let Some(hole) = seek(offset, Whence::SeekHole).filter(|hole| *hole < len) else {
            break;
        };
        let data = seek(hole, Whence::SeekData).unwrap_or(len).min(len);
        if data <= hole {
            break;
        }
        holes.push(hole..data);
        offset = data;
    }
    holes
}

pub fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
    let flags = fcntl(fd, FcntlArg::F_GETFL).map_err(io::Error::from)?;
    let next = OFlag::from_bits_retain(flags) | OFlag::O_NONBLOCK;
    fcntl(fd, FcntlArg::F_SETFL(next)).map_err(io::Error::from)?;
    Ok(())
}

pub fn poll_single(
    fd: BorrowedFd<'_>,
    readable: bool,
    writable: bool,
    timeout: Duration,
) -> io::Result<bool> {
    let mut flags = PollFlags::empty();
    if readable {
        flags |= PollFlags::POLLIN;
    }
    if writable {
        flags |= PollFlags::POLLOUT;
    }
    let ms = PollTimeout::try_from(timeout).unwrap_or(PollTimeout::MAX);
    let mut pfds = [PollFd::new(fd, flags)];
    loop {
        match poll(&mut pfds, ms) {
            Ok(_) => return Ok(pfds[0].revents().is_some_and(|r| !r.is_empty())),
            Err(Errno::EINTR) => {}
            Err(err) => return Err(io::Error::from(err)),
        }
    }
}

pub fn poll_two(
    sock: BorrowedFd<'_>,
    readable: bool,
    writable: bool,
    wake: BorrowedFd<'_>,
) -> io::Result<(bool, bool)> {
    let mut flags = PollFlags::empty();
    if readable {
        flags |= PollFlags::POLLIN;
    }
    if writable {
        flags |= PollFlags::POLLOUT;
    }
    let mut pfds = [
        PollFd::new(sock, flags),
        PollFd::new(wake, PollFlags::POLLIN),
    ];
    loop {
        match poll(&mut pfds, PollTimeout::NONE) {
            Ok(_) => {
                return Ok((
                    pfds[0].revents().is_some_and(|r| !r.is_empty()),
                    pfds[1].revents().is_some_and(|r| !r.is_empty()),
                ));
            }
            Err(Errno::EINTR) => {}
            Err(err) => return Err(io::Error::from(err)),
        }
    }
}

pub fn connect_nonblocking_socket(address: SocketAddr) -> io::Result<OwnedFd> {
    let family = if address.is_ipv4() {
        AddressFamily::Inet
    } else {
        AddressFamily::Inet6
    };
    let fd = socket(family, SockType::Stream, SockFlag::empty(), None).map_err(io::Error::from)?;
    set_cloexec(std::os::fd::AsFd::as_fd(&fd))?;
    set_nonblocking(std::os::fd::AsFd::as_fd(&fd))?;
    let res = match address {
        SocketAddr::V4(v4) => {
            let sa = SockaddrIn::from(v4);
            connect(fd.as_raw_fd(), &sa)
        }
        SocketAddr::V6(v6) => {
            let sa = SockaddrIn6::from(v6);
            connect(fd.as_raw_fd(), &sa)
        }
    };
    match res {
        Ok(()) | Err(Errno::EINPROGRESS) => Ok(fd),
        Err(err) => Err(io::Error::from(err)),
    }
}

pub fn socket_error(fd: BorrowedFd<'_>) -> io::Result<Option<io::Error>> {
    let code = getsockopt(&fd, SocketError).map_err(io::Error::from)?;
    Ok((code != 0).then(|| io::Error::from_raw_os_error(code)))
}

#[must_use]
pub fn process_cpu() -> Duration {
    let Ok(usage) = getrusage(UsageWho::RUSAGE_SELF) else {
        return Duration::ZERO;
    };
    let to_dur = |tv: nix::sys::time::TimeVal| {
        Duration::new(
            u64::try_from(tv.tv_sec()).unwrap_or(0),
            u32::try_from(tv.tv_usec())
                .unwrap_or(0)
                .saturating_mul(1000),
        )
    };
    to_dur(usage.user_time()).saturating_add(to_dur(usage.system_time()))
}

pub fn kill_process(pid: i32, sig: i32) -> io::Result<()> {
    let nix_sig = NixSignal::try_from(sig).map_err(io::Error::from)?;
    kill(Pid::from_raw(pid), nix_sig).map_err(io::Error::from)
}

pub fn waitpid_status(pid: i32, nohang: bool) -> io::Result<Option<WaitStatus>> {
    let flags = if nohang {
        Some(WaitPidFlag::WNOHANG)
    } else {
        None
    };
    match waitpid(Pid::from_raw(pid), flags) {
        Ok(WaitStatus::StillAlive) => Ok(None),
        Ok(status) => Ok(Some(status)),
        Err(err) => Err(io::Error::from(err)),
    }
}

pub fn kqueue_create() -> io::Result<Kqueue> {
    Kqueue::new().map_err(io::Error::from)
}

pub fn kqueue_watch_exit(kq: &Kqueue, pid: u32) -> io::Result<()> {
    let ev = KEvent::new(
        usize::try_from(pid).unwrap_or(0),
        EventFilter::EVFILT_PROC,
        EvFlags::EV_ADD | EvFlags::EV_ONESHOT,
        FilterFlag::NOTE_EXIT | FilterFlag::NOTE_EXITSTATUS,
        0,
        0,
    );
    kq.kevent(&[ev], &mut [], None).map_err(io::Error::from)?;
    Ok(())
}

pub fn kqueue_poll_exit(kq: &Kqueue, timeout: Duration) -> io::Result<Option<(u32, i32)>> {
    let mut out = [KEvent::new(
        0,
        EventFilter::EVFILT_PROC,
        EvFlags::empty(),
        FilterFlag::empty(),
        0,
        0,
    )];
    let ts = nix::sys::time::TimeSpec::from_duration(timeout);
    match kq.kevent(&[], &mut out, Some(*ts.as_ref())) {
        Ok(n) if n > 0 => {
            let pid = u32::try_from(out[0].ident()).ok();
            let raw_status = i32::try_from(out[0].data() & 0xffff).unwrap_or(0);
            Ok(pid.map(|p| (p, raw_status)))
        }
        Ok(_) | Err(Errno::EINTR) => Ok(None),
        Err(err) => Err(io::Error::from(err)),
    }
}

pub fn create_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let (read_fd, write_fd) = nix::unistd::pipe().map_err(io::Error::from)?;
    set_cloexec(std::os::fd::AsFd::as_fd(&read_fd))?;
    set_cloexec(std::os::fd::AsFd::as_fd(&write_fd))?;
    set_nonblocking(std::os::fd::AsFd::as_fd(&read_fd))?;
    set_nonblocking(std::os::fd::AsFd::as_fd(&write_fd))?;
    Ok((read_fd, write_fd))
}

fn set_cloexec(fd: BorrowedFd<'_>) -> io::Result<()> {
    fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).map_err(io::Error::from)?;
    Ok(())
}

pub fn poll_two_readable(
    a: BorrowedFd<'_>,
    b: BorrowedFd<'_>,
    timeout: Duration,
) -> io::Result<(bool, bool)> {
    let ms = PollTimeout::try_from(timeout).unwrap_or(PollTimeout::MAX);
    let mut pfds = [
        PollFd::new(a, PollFlags::POLLIN),
        PollFd::new(b, PollFlags::POLLIN),
    ];
    loop {
        match poll(&mut pfds, ms) {
            Ok(_) => {
                return Ok((
                    pfds[0].revents().is_some_and(|r| !r.is_empty()),
                    pfds[1].revents().is_some_and(|r| !r.is_empty()),
                ));
            }
            Err(Errno::EINTR) => {}
            Err(err) => return Err(io::Error::from(err)),
        }
    }
}

pub fn drain_pipe(fd: BorrowedFd<'_>) {
    let mut buf = [0_u8; 64];
    loop {
        match nix::unistd::read(fd, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
}

pub fn signal_pipe(fd: BorrowedFd<'_>) {
    let _ = nix::unistd::write(fd, &[1_u8]);
}
