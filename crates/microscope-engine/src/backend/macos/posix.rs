//! Process, `kqueue`, and self-pipe POSIX helpers for `backend::macos`
//! backed by `nix` and [`crate::backend::unix`] (zero `unsafe`).

use std::io;
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::time::Duration;

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};
use nix::sys::resource::{UsageWho, getrusage};
use nix::sys::signal::{Signal as NixSignal, kill};
use nix::sys::time::TimeValLike as _;
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::time::{ClockId, clock_gettime};
use nix::unistd::Pid;

pub use crate::backend::unix::{
    access_executable, connect_nonblocking_socket, effective_uid, hostname, mkfifo_0600, page_size,
    poll_socket as poll_single, poll_two, set_cloexec, set_nonblocking, socket_error,
    sparse_file_holes,
};

#[must_use]
pub fn monotonic_ns() -> u64 {
    clock_gettime(ClockId::CLOCK_MONOTONIC)
        .ok()
        .and_then(|ts| u64::try_from(ts.num_nanoseconds()).ok())
        .unwrap_or(0)
}

#[must_use]
pub fn thread_cpu() -> Duration {
    clock_gettime(ClockId::CLOCK_THREAD_CPUTIME_ID)
        .ok()
        .and_then(|ts| u64::try_from(ts.num_nanoseconds()).ok())
        .map_or(Duration::ZERO, Duration::from_nanos)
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

/// Non-blocking `waitpid(pid, WNOHANG | WUNTRACED)` used during `PT_DETACH` to
/// confirm XNU has finished `bsd_exception` and parked the target in `stop(p)`.
pub fn waitpid_stopped(pid: i32) -> io::Result<Option<WaitStatus>> {
    match waitpid(
        Pid::from_raw(pid),
        Some(WaitPidFlag::WNOHANG | WaitPidFlag::WUNTRACED),
    ) {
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
    set_cloexec(read_fd.as_fd())?;
    set_cloexec(write_fd.as_fd())?;
    set_nonblocking(read_fd.as_fd())?;
    set_nonblocking(write_fd.as_fd())?;
    Ok((read_fd, write_fd))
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

const SZOMB: u32 = 5;
/// `PROC_FLAG_TRACED` from `<sys/proc_info.h>` (distinct from `<sys/proc.h>` `P_TRACED`).
const PROC_FLAG_TRACED: u32 = 0x0000_0002;

#[must_use]
pub fn process_start_time(pid: i32) -> Option<u64> {
    let info = super::sys::proc_bsdinfo(u32::try_from(pid).ok()?)?;
    Some(
        info.pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec),
    )
}

#[must_use]
pub fn process_exited(pid: u32) -> bool {
    super::sys::proc_bsdinfo(pid).is_none_or(|info| info.pbi_status == SZOMB)
}

#[must_use]
pub fn is_process_ptraced(pid: u32) -> bool {
    super::sys::proc_bsdinfo(pid).is_some_and(|info| (info.pbi_flags & PROC_FLAG_TRACED) != 0)
}

#[must_use]
pub fn proc_bsd_summary(pid: u32) -> Option<super::types::ProcessSummary> {
    let info = super::sys::proc_bsdinfo(pid)?;
    let n = super::types::c_bytes_to_string(&info.pbi_name);
    let name = if n.is_empty() {
        super::types::c_bytes_to_string(&info.pbi_comm)
    } else {
        n
    };
    Some(super::types::ProcessSummary {
        pid,
        ppid: info.pbi_ppid,
        uid: info.pbi_ruid,
        name,
        path: super::sys::process_path(pid),
        start_time_us: info
            .pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec),
    })
}

#[must_use]
pub fn list_listening_tcp_ports(pid: u32) -> Vec<u16> {
    let mut ports = Vec::new();
    super::sys::for_each_socket_fd(pid, |buf| {
        if let Some(port) = super::types::parse_listening_tcp_port(buf) {
            ports.push(port);
        }
    });
    ports.sort_unstable();
    ports.dedup();
    ports
}

#[must_use]
pub fn list_listening_loopback_sockets(pid: u32) -> Vec<std::net::SocketAddr> {
    let mut addrs = Vec::new();
    super::sys::for_each_socket_fd(pid, |buf| {
        if let Some(addr) = super::types::parse_listening_loopback_socket(buf) {
            addrs.push(addr);
        }
    });
    addrs.sort_unstable();
    addrs.dedup();
    addrs
}
