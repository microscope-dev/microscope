//! Safe POSIX host primitives shared by `backend::linux` and `backend::macos`
//! via `nix` and `rustix` (zero `unsafe`).

use std::fs;
use std::io::{self, Read as _};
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
pub fn readable_fd(fd: BorrowedFd<'_>, timeout: Duration) -> bool {
    let mut fds = [nix::poll::PollFd::new(fd, nix::poll::PollFlags::POLLIN)];
    let timeout = nix::poll::PollTimeout::try_from(timeout).unwrap_or(nix::poll::PollTimeout::MAX);
    matches!(nix::poll::poll(&mut fds, timeout), Ok(n) if n > 0)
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
    #[allow(
        clippy::useless_conversion,
        reason = "st_mode is u16 on macOS and u32 on Linux"
    )]
    let mode = u32::from(stat.st_mode) & 0o777;
    Ok(stat.st_uid == effective_uid() && mode == 0o700)
}

pub const OWNER_PID_FILE: &str = "owner.pid";

fn is_microscope_temp_dir_name(name: &str) -> bool {
    let hex = name
        .strip_prefix(microscope_lang_python::BOOTSTRAP_DIRECTORY_PREFIX)
        .or_else(|| name.strip_prefix(microscope_lang_python::SCRIPT_DIRECTORY_PREFIX));
    hex.is_some_and(|rest| {
        rest.len() == 32
            && rest
                .as_bytes()
                .iter()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn is_known_microscope_artifact(name: &str) -> bool {
    matches!(
        name,
        "hook.so"
            | "hook.dylib"
            | "owner.pid"
            | "wake"
            | "sitecustomize.py"
            | "pid"
            | "pid.new"
            | "init-error.txt"
    ) || name
        .strip_prefix("agent-")
        .and_then(|rest| rest.strip_suffix(".py"))
        .is_some_and(|generation| {
            !generation.is_empty() && generation.bytes().all(|b| b.is_ascii_digit())
        })
        || name
            .strip_prefix("wake-")
            .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()))
}

fn process_absent(pid: u32) -> bool {
    let Ok(raw) = i32::try_from(pid) else {
        return false;
    };
    if raw <= 0 {
        return false;
    }
    matches!(
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), None),
        Err(Errno::ESRCH)
    )
}

/// Removes stale `.microscope-*` directories under `parent` whose recorded owner
/// debugger PID is no longer alive (e.g. left behind after `kill -9`).
pub fn cleanup_stale_microscope_dirs(parent: &Path) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    let own_pid = std::process::id();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !is_microscope_temp_dir_name(name_str) {
            continue;
        }
        let dir_path = entry.path();
        if !validate_private_dir(&dir_path).unwrap_or(false) {
            continue;
        }
        let Ok(mut owner_file) = open_nonblock_no_follow(&dir_path.join(OWNER_PID_FILE)) else {
            continue;
        };
        let mut buf = [0_u8; 32];
        let Ok(read) = owner_file.read(&mut buf) else {
            continue;
        };
        let Some(owner_pid) = std::str::from_utf8(buf.get(..read).unwrap_or_default())
            .ok()
            .and_then(|text| text.trim().parse::<u32>().ok())
        else {
            continue;
        };
        if owner_pid == own_pid || !process_absent(owner_pid) {
            continue;
        }
        let Ok(children) = fs::read_dir(&dir_path) else {
            continue;
        };
        let mut all_known = true;
        let mut to_remove = Vec::new();
        for child in children.flatten() {
            let child_name = child.file_name();
            let Some(child_str) = child_name.to_str() else {
                all_known = false;
                break;
            };
            if !is_known_microscope_artifact(child_str) {
                all_known = false;
                break;
            }
            let child_path = child.path();
            if fs::symlink_metadata(&child_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
                all_known = false;
                break;
            }
            to_remove.push(child_path);
        }
        if !all_known {
            continue;
        }
        for file in to_remove {
            let _ = fs::remove_file(file);
        }
        let _ = fs::remove_dir(&dir_path);
    }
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

#[cfg(test)]
mod stale_cleanup_tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt as _;

    #[test]
    fn cleanup_stale_microscope_dirs_removes_only_dead_owner_dirs() {
        let root = std::env::temp_dir().join(format!(
            "microscope-stale-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        fs::create_dir_all(&root).expect("create test root");

        // Spawn a short-lived child and reap it so its PID is guaranteed absent.
        let mut exited = std::process::Command::new("true")
            .spawn()
            .expect("spawn true");
        let dead_pid = exited.id();
        let _ = exited.wait();

        let make_dir = |name: &str, pid: u32, extra: Option<(&str, &str)>| {
            let dir = root.join(name);
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&dir)
                .expect("create private dir");
            fs::write(dir.join(OWNER_PID_FILE), pid.to_string()).expect("write owner.pid");
            fs::write(dir.join("hook.so"), b"fake").expect("write hook.so");
            if let Some((file, contents)) = extra {
                fs::write(dir.join(file), contents).expect("write extra");
            }
            dir
        };

        let stale_agent = make_dir(
            ".microscope-0123456789abcdef0123456789abcdef",
            dead_pid,
            None,
        );
        let stale_launch = make_dir(
            ".microscope-python-fedcba9876543210fedcba9876543210",
            dead_pid,
            Some(("sitecustomize.py", "pass")),
        );
        let live_agent = make_dir(
            ".microscope-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            std::process::id(),
            None,
        );
        let foreign_file = make_dir(
            ".microscope-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            dead_pid,
            Some(("keep-me.txt", "foreign")),
        );

        cleanup_stale_microscope_dirs(&root);

        assert!(!stale_agent.exists(), "stale agent dir should be removed");
        assert!(!stale_launch.exists(), "stale launch dir should be removed");
        assert!(live_agent.exists(), "live owner dir must be preserved");
        assert!(
            foreign_file.exists(),
            "dir with unknown file must be preserved"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
