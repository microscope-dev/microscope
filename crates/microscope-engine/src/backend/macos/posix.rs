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
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;

pub use crate::backend::unix::{
    access_executable, connect_nonblocking_socket, effective_uid, hostname, mkfifo_0600, page_size,
    poll_socket as poll_single, poll_two, set_cloexec, set_nonblocking, socket_error,
    sparse_file_holes,
};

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
