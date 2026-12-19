//! Safe POSIX host primitives shared by `backend::linux` and `backend::macos`
//! via `nix` and `rustix` (zero `unsafe`).

use std::fs;
use std::io;
use std::net::SocketAddr;
use std::ops::Range;
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd, OwnedFd};
use std::path::Path;
use std::time::Duration;

use nix::errno::Errno;
use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl, open};
use nix::sys::socket::{
    AddressFamily, SockFlag, SockType, SockaddrIn, SockaddrIn6, connect, getsockopt, socket,
    sockopt::SocketError,
};
use nix::sys::stat::{Mode, fstat};
use nix::unistd::{AccessFlags, Whence, access, gethostname, lseek, mkfifo};

#[must_use]
pub fn hostname() -> Option<String> {
    gethostname()
        .ok()
        .and_then(|s| s.into_string().ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

#[must_use]
pub fn host_kernel_release() -> String {
    nix::sys::utsname::uname()
        .ok()
        .map(|u| u.release().to_string_lossy().trim().to_owned())
        .unwrap_or_default()
}

#[must_use]
pub fn page_size() -> usize {
    rustix::param::page_size()
}

#[must_use]
pub fn effective_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

#[must_use]
pub fn access_executable(path: &Path) -> bool {
    access(path, AccessFlags::X_OK).is_ok()
}

#[must_use]
pub fn is_esrch(error: &io::Error) -> bool {
    error.raw_os_error() == Some(Errno::ESRCH as i32)
}

#[must_use]
pub fn esrch_error() -> io::Error {
    io::Error::from_raw_os_error(Errno::ESRCH as i32)
}

/// Scans sparse file holes via `SEEK_HOLE`/`SEEK_DATA`.
#[must_use]
pub fn sparse_file_holes(file: &fs::File, len: u64) -> Vec<Range<u64>> {
    let seek = |offset: u64, whence: Whence| -> Option<u64> {
        let off = i64::try_from(offset).ok()?;
        lseek(file.as_fd(), off, whence)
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

pub fn mkfifo_0600(path: &Path) -> io::Result<()> {
    mkfifo(path, Mode::S_IRUSR | Mode::S_IWUSR).map_err(io::Error::from)
}

pub fn open_nonblock_read(path: &Path) -> io::Result<fs::File> {
    open(
        path,
        OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map(fs::File::from)
    .map_err(io::Error::from)
}

pub fn open_nonblock_no_follow(path: &Path) -> io::Result<fs::File> {
    open(
        path,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map(fs::File::from)
    .map_err(io::Error::from)
}

pub fn open_fifo_rdwr_nonblock_nofollow(path: &Path) -> io::Result<OwnedFd> {
    open(
        path,
        OFlag::O_RDWR | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
        Mode::empty(),
    )
    .map_err(io::Error::from)
}

pub fn validate_private_dir(path: &Path) -> io::Result<bool> {
    let fd = open(
        path,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    let stat = fstat(&fd).map_err(io::Error::from)?;
    #[expect(
        clippy::unnecessary_cast,
        reason = "st_mode is u16 on Darwin and u32 on Linux"
    )]
    let mode = u32::from(stat.st_mode) & 0o777;
    Ok(stat.st_uid == effective_uid() && mode == 0o700)
}

pub fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
    let flags = fcntl(fd, FcntlArg::F_GETFL).map_err(io::Error::from)?;
    let next = OFlag::from_bits_retain(flags) | OFlag::O_NONBLOCK;
    fcntl(fd, FcntlArg::F_SETFL(next)).map_err(io::Error::from)?;
    Ok(())
}

pub fn set_cloexec(fd: BorrowedFd<'_>) -> io::Result<()> {
    fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).map_err(io::Error::from)?;
    Ok(())
}

pub fn poll_socket(
    fd: BorrowedFd<'_>,
    readable: bool,
    writable: bool,
    timeout: Duration,
) -> io::Result<bool> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::io::Errno as RustixErrno;

    let mut flags = PollFlags::empty();
    if readable {
        flags |= PollFlags::IN;
    }
    if writable {
        flags |= PollFlags::OUT;
    }
    let Ok(ts) = Timespec::try_from(timeout) else {
        return Ok(false);
    };
    let mut fds = [PollFd::from_borrowed_fd(fd, flags)];
    match poll(&mut fds, Some(&ts)) {
        Ok(_) | Err(RustixErrno::INTR) => Ok(!fds[0].revents().is_empty()),
        Err(error) => Err(error.into()),
    }
}

pub fn poll_two(
    socket: BorrowedFd<'_>,
    readable: bool,
    writable: bool,
    wake: BorrowedFd<'_>,
) -> io::Result<(bool, bool)> {
    use rustix::event::{PollFd, PollFlags, poll};
    use rustix::io::Errno as RustixErrno;

    let mut flags = PollFlags::empty();
    if readable {
        flags |= PollFlags::IN;
    }
    if writable {
        flags |= PollFlags::OUT;
    }
    let mut fds = [
        PollFd::from_borrowed_fd(socket, flags),
        PollFd::from_borrowed_fd(wake, PollFlags::IN),
    ];
    loop {
        match poll(&mut fds, None) {
            Ok(_) => return Ok((!fds[0].revents().is_empty(), !fds[1].revents().is_empty())),
            Err(RustixErrno::INTR) => {}
            Err(error) => return Err(error.into()),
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
    set_cloexec(fd.as_fd())?;
    set_nonblocking(fd.as_fd())?;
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
