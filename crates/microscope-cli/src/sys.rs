//! Host OS filesystem, socket, browser, and process adapters for `microscope-cli`.
//!
//! Isolates Linux-specific `openat2`/`/proc/self/fd`/`ADDR_NO_RANDOMIZE` and
//! Darwin `sun_path`/browser-opener differences in one file so all other
//! modules in `microscope-cli` remain free of `cfg(target_os)`.

use std::fs::{File, ReadDir};
use std::io;
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

#[cfg(target_os = "linux")]
use nix::fcntl::{AT_FDCWD, OFlag, OpenHow, ResolveFlag, openat2};
use nix::fcntl::{FcntlArg, FdFlag, fcntl};
#[cfg(not(target_os = "linux"))]
use nix::fcntl::{OFlag, openat};
use nix::poll::{PollFd, PollFlags, PollTimeout};
use nix::sys::signal::{self, SaFlags, SigAction, SigHandler, SigSet, Signal};
#[cfg(not(target_os = "linux"))]
use nix::sys::stat::Mode;
use nix::sys::termios::{self, SetArg, Termios};

/// Whether the host kernel exposes `/proc/self/cwd` natively.
pub const HAS_PROC_SELF_CWD: bool = cfg!(target_os = "linux");

/// Maximum Unix domain socket path length without trailing NUL
/// (`108 - 1` on Linux, `104 - 1` on Darwin/BSD).
#[cfg(target_os = "macos")]
pub const MAX_SOCKET_PATH: usize = 103;
#[cfg(not(target_os = "macos"))]
pub const MAX_SOCKET_PATH: usize = 107;

/// Builds a [`Command`] that clears ambient Linux capabilities (such as
/// `CAP_BPF` and `CAP_PERFMON`) before `exec` so helper programs (`edit`,
/// pagers, `git`, browser openers) never inherit microscope's privileges.
#[must_use]
pub fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    microscope_engine::backend::clear_ambient_caps_on_exec(&mut cmd);
    cmd
}

/// Opens `url` in the user's desktop browser (`open` on macOS, `xdg-open` elsewhere).
pub fn open_url_in_browser(url: &str) -> io::Result<Child> {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    command(opener)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

/// Disables ASLR before `exec` where supported (`ADDR_NO_RANDOMIZE` on Linux).
#[cfg_attr(
    not(target_os = "linux"),
    allow(
        clippy::missing_const_for_fn,
        reason = "Linux implementation calls nix::sys::personality which is not const"
    )
)]
pub fn disable_aslr_before_exec() {
    #[cfg(target_os = "linux")]
    {
        use nix::sys::personality::{self, Persona};
        if let Ok(persona) = personality::get() {
            let _ = personality::set(persona | Persona::ADDR_NO_RANDOMIZE);
        }
    }
}

/// Opens `path` as a directory without following symlinks and returns `(dir_fd, entries)`.
pub fn open_nofollow_dir(path: &Path) -> io::Result<(File, ReadDir)> {
    #[cfg(target_os = "linux")]
    {
        let directory = File::from(openat2(
            AT_FDCWD,
            path,
            OpenHow::new()
                .flags(OFlag::O_DIRECTORY | OFlag::O_CLOEXEC)
                .resolve(ResolveFlag::RESOLVE_NO_SYMLINKS),
        )?);
        let entries = std::fs::read_dir(format!("/proc/self/fd/{}", directory.as_raw_fd()))?;
        Ok((directory, entries))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(io::Error::other(
                "views directory is a symlink or not a directory",
            ));
        }
        let fd = nix::fcntl::open(
            path,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        let directory = File::from(fd);
        let entries = std::fs::read_dir(path)?;
        Ok((directory, entries))
    }
}

/// Opens a regular file `name` directly beneath `directory` without following symlinks,
/// verifying it is a regular file (never a FIFO or device) no larger than `max_bytes`.
pub fn open_regular_file_beneath(
    directory: &File,
    name: &Path,
    max_bytes: u64,
) -> io::Result<File> {
    #[cfg(target_os = "linux")]
    {
        let fd = File::from(openat2(
            directory,
            name,
            OpenHow::new()
                .flags(OFlag::O_PATH | OFlag::O_CLOEXEC)
                .resolve(ResolveFlag::RESOLVE_NO_SYMLINKS | ResolveFlag::RESOLVE_BENEATH),
        )?);
        let metadata = fd.metadata()?;
        if !metadata.is_file() || metadata.len() > max_bytes {
            return Err(io::Error::other(
                "not a regular file or exceeds view size limit",
            ));
        }
        File::open(format!("/proc/self/fd/{}", fd.as_raw_fd()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let fd = openat(
            directory,
            name,
            OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?;
        let file = File::from(fd);
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() > max_bytes {
            return Err(io::Error::other(
                "not a regular file or exceeds view size limit",
            ));
        }
        Ok(file)
    }
}

/// RAII handle keeping a shortened Unix socket address valid across `bind`/`connect`.
pub enum SocketPathGuard {
    #[cfg(target_os = "linux")]
    Directory(
        #[expect(
            dead_code,
            reason = "RAII fd keeps /proc/self/fd/<fd> open across bind/connect"
        )]
        File,
    ),
    #[cfg(not(target_os = "linux"))]
    Symlink(PathBuf),
}

impl SocketPathGuard {
    #[cfg(test)]
    #[must_use]
    #[cfg_attr(
        target_os = "linux",
        allow(
            clippy::missing_const_for_fn,
            reason = "non-Linux branch calls PathBuf::as_path which is not const"
        )
    )]
    #[cfg_attr(
        not(target_os = "linux"),
        allow(
            clippy::unnecessary_wraps,
            reason = "Linux branch returns None so signature stays Option<&Path>"
        )
    )]
    pub fn transient_symlink(&self) -> Option<&Path> {
        match self {
            #[cfg(target_os = "linux")]
            Self::Directory(_) => None,
            #[cfg(not(target_os = "linux"))]
            Self::Symlink(link) => Some(link.as_path()),
        }
    }
}

impl Drop for SocketPathGuard {
    fn drop(&mut self) {
        match self {
            #[cfg(target_os = "linux")]
            Self::Directory(_) => {}
            #[cfg(not(target_os = "linux"))]
            Self::Symlink(link) => {
                let _ = std::fs::remove_file(link);
            }
        }
    }
}

/// Shortens `path` to fit within the kernel's `sun_path` limit: via
/// `/proc/self/fd/<dir>/<name>` on Linux, or relative-to-cwd / transient `/tmp`
/// symlink on Darwin/BSD.
pub fn socket_address(path: &Path) -> io::Result<(PathBuf, Option<SocketPathGuard>)> {
    if path.as_os_str().len() <= MAX_SOCKET_PATH {
        return Ok((path.to_path_buf(), None));
    }

    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok((path.to_path_buf(), None));
    };

    #[cfg(target_os = "linux")]
    {
        let directory = File::open(parent)?;
        let short = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd())).join(name);
        Ok((short, Some(SocketPathGuard::Directory(directory))))
    }
    #[cfg(not(target_os = "linux"))]
    {
        if let Ok(cwd) = std::env::current_dir()
            && let Ok(rel) = path.strip_prefix(&cwd)
            && !rel.as_os_str().is_empty()
            && rel.as_os_str().len() <= MAX_SOCKET_PATH
        {
            return Ok((rel.to_path_buf(), None));
        }
        let abs_parent = std::fs::canonicalize(parent)?;
        let canonical_candidate = abs_parent.join(name);
        if canonical_candidate.as_os_str().len() <= MAX_SOCKET_PATH {
            return Ok((canonical_candidate, None));
        }
        for _ in 0..16 {
            let mut rnd = [0_u8; 8];
            getrandom::fill(&mut rnd).map_err(|err| {
                io::Error::other(format!("CSPRNG failed generating socket symlink: {err}"))
            })?;
            let mut hex = String::with_capacity(16);
            for b in rnd {
                use std::fmt::Write as _;
                let _ = write!(hex, "{b:02x}");
            }
            let link_path = PathBuf::from(format!("/tmp/.us-{hex}"));
            match std::os::unix::fs::symlink(&abs_parent, &link_path) {
                Ok(()) => {
                    let short = link_path.join(name);
                    if short.as_os_str().len() <= MAX_SOCKET_PATH {
                        return Ok((short, Some(SocketPathGuard::Symlink(link_path))));
                    }
                    let _ = std::fs::remove_file(&link_path);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Unix socket path {} exceeds {MAX_SOCKET_PATH}-byte sun_path limit",
                path.display()
            ),
        ))
    }
}

/// Terminal window geometry returned by `TIOCGWINSZ`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TtyWindowSize {
    pub cols: u16,
    pub rows: u16,
    pub xpixel: u16,
    pub ypixel: u16,
}

/// Returns `true` iff the current process group is the foreground process group
/// of the controlling terminal `fd` (`tcgetpgrp(fd) == getpgrp()`).
///
/// Checking this *before* `tcsetattr` prevents backgrounded jobs from being
/// stopped with `SIGTTOU`.
#[must_use]
pub fn is_foreground_tty(fd: BorrowedFd<'_>) -> bool {
    let pgrp = nix::unistd::getpgrp();
    nix::unistd::tcgetpgrp(fd).is_ok_and(|fg| fg == pgrp)
}

/// Queries terminal cell and pixel dimensions via `TIOCGWINSZ`.
pub fn tty_window_size(fd: BorrowedFd<'_>) -> io::Result<TtyWindowSize> {
    let mut ws = nix::libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    #[expect(
        unsafe_code,
        reason = "TIOCGWINSZ ioctl has no safe wrapper in nix without unsafe ioctl macros"
    )]
    // SAFETY: `fd` is a valid borrowed descriptor and `&raw mut ws` points to a
    // properly aligned `libc::winsize` struct writable by the kernel.
    let rc = unsafe { nix::libc::ioctl(fd.as_raw_fd(), nix::libc::TIOCGWINSZ, &raw mut ws) };
    if rc == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(TtyWindowSize {
        cols: ws.ws_col,
        rows: ws.ws_row,
        xpixel: ws.ws_xpixel,
        ypixel: ws.ws_ypixel,
    })
}

/// Opens the controlling terminal device read-write with `O_CLOEXEC | O_NOCTTY`
/// for direct query/reply I/O.
///
/// Prefers the concrete slave device path (`ttyname(stdout)`, e.g. `/dev/ttysNNN` on
/// macOS or `/dev/pts/N` on Linux) because macOS XNU `poll(2)` returns `POLLNVAL` on
/// the cloning `/dev/tty` vnode, while still working when `stdin` is redirected.
/// Falls back to `/dev/tty` if `ttyname` is unavailable.
pub fn open_controlling_tty() -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    let stdout = io::stdout();
    if let Ok(path) = nix::unistd::ttyname(stdout.as_fd())
        && let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(nix::libc::O_NOCTTY)
            .open(&path)
    {
        return Ok(file);
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(nix::libc::O_NOCTTY)
        .open("/dev/tty")
}

/// RAII guard capturing the controlling TTY's initial cooked `termios` before any
/// interactive viewer or child process touches it, and restoring it on drop or
/// explicit [`restore`](Self::restore) as long as this process is still in the
/// foreground process group.
pub struct SavedTermiosGuard {
    fd: OwnedFd,
    saved: Termios,
}

impl SavedTermiosGuard {
    /// Captures the controlling TTY's current `termios` if stdout is a foreground TTY.
    #[must_use]
    pub fn capture() -> Option<Self> {
        let tty = open_controlling_tty().ok()?;
        if !is_foreground_tty(tty.as_fd()) {
            return None;
        }
        let fd = tty.as_fd().try_clone_to_owned().ok()?;
        let saved = termios::tcgetattr(fd.as_fd()).ok()?;
        Some(Self { fd, saved })
    }

    /// Restores the captured `termios` if this process is still foreground on the TTY.
    pub fn restore(&self) {
        if is_foreground_tty(self.fd.as_fd()) {
            let _ = termios::tcsetattr(self.fd.as_fd(), SetArg::TCSANOW, &self.saved);
        }
    }
}

impl Drop for SavedTermiosGuard {
    fn drop(&mut self) {
        self.restore();
    }
}

/// RAII guard switching a TTY descriptor to raw mode (`cfmakeraw`) and restoring
/// the exact saved `termios` on drop or explicit [`restore`](Self::restore).
pub struct RawModeGuard {
    fd: OwnedFd,
    saved: Termios,
    restored: bool,
}

impl RawModeGuard {
    /// Enters raw mode on `fd` (duplicating the fd so the guard remains self-contained).
    pub fn enter(fd: BorrowedFd<'_>) -> io::Result<Self> {
        let dup = fd.try_clone_to_owned()?;
        let saved = termios::tcgetattr(dup.as_fd()).map_err(io::Error::from)?;
        let mut raw = saved.clone();
        termios::cfmakeraw(&mut raw);
        termios::tcsetattr(dup.as_fd(), SetArg::TCSANOW, &raw).map_err(io::Error::from)?;
        Ok(Self {
            fd: dup,
            saved,
            restored: false,
        })
    }

    /// Restores the saved `termios` immediately.
    pub fn restore(&mut self) -> io::Result<()> {
        if self.restored {
            return Ok(());
        }
        self.restored = true;
        termios::tcsetattr(self.fd.as_fd(), SetArg::TCSANOW, &self.saved).map_err(io::Error::from)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if !self.restored {
            self.restored = true;
            let _ = termios::tcsetattr(self.fd.as_fd(), SetArg::TCSANOW, &self.saved);
        }
    }
}

/// Polls `fd` for readability up to `timeout`, returning an error immediately on
/// `POLLERR | POLLNVAL` so callers never busy-spin on unsupported vnodes.
pub fn poll_readable(fd: BorrowedFd<'_>, timeout: Duration) -> io::Result<bool> {
    let ms = if timeout.is_zero() {
        0u16
    } else {
        u16::try_from(timeout.as_millis().max(1)).unwrap_or(u16::MAX)
    };
    let mut fds = [PollFd::new(fd, PollFlags::POLLIN)];
    match nix::poll::poll(&mut fds, PollTimeout::from(ms)) {
        Ok(0) | Err(nix::errno::Errno::EINTR) => Ok(false),
        Ok(_) => {
            let revents = fds[0].revents().unwrap_or(PollFlags::empty());
            if revents.intersects(PollFlags::POLLERR | PollFlags::POLLNVAL) {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "terminal fd reported poll error",
                ));
            }
            Ok(revents.intersects(PollFlags::POLLIN | PollFlags::POLLHUP))
        }
        Err(e) => Err(io::Error::from(e)),
    }
}

/// Reads available bytes from `fd` via `nix::unistd::read`.
pub fn read_fd(fd: BorrowedFd<'_>, buf: &mut [u8]) -> io::Result<usize> {
    match nix::unistd::read(fd, buf) {
        Ok(n) => Ok(n),
        Err(nix::errno::Errno::EINTR) => Err(io::Error::from(io::ErrorKind::Interrupted)),
        Err(nix::errno::Errno::EAGAIN) => Err(io::Error::from(io::ErrorKind::WouldBlock)),
        Err(e) => Err(io::Error::from(e)),
    }
}

/// Polls 2 file descriptors simultaneously for readability (`POLLIN | POLLHUP`),
/// returning `[fd0_ready, fd1_ready]` and propagating `POLLERR | POLLNVAL` on fd 0.
pub fn poll_two_fds(
    fd0: BorrowedFd<'_>,
    fd1: BorrowedFd<'_>,
    timeout: Duration,
) -> io::Result<[bool; 2]> {
    let ms = if timeout.is_zero() {
        0u16
    } else {
        u16::try_from(timeout.as_millis().max(1)).unwrap_or(u16::MAX)
    };
    let mut fds = [
        PollFd::new(fd0, PollFlags::POLLIN),
        PollFd::new(fd1, PollFlags::POLLIN),
    ];
    match nix::poll::poll(&mut fds, PollTimeout::from(ms)) {
        Ok(0) | Err(nix::errno::Errno::EINTR) => Ok([false, false]),
        Ok(_) => {
            let r0 = fds[0].revents().unwrap_or(PollFlags::empty());
            if r0.intersects(PollFlags::POLLERR | PollFlags::POLLNVAL) {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "terminal fd reported poll error",
                ));
            }
            let r1 = fds[1].revents().unwrap_or(PollFlags::empty());
            Ok([
                r0.intersects(PollFlags::POLLIN | PollFlags::POLLHUP),
                r1.intersects(PollFlags::POLLIN | PollFlags::POLLHUP),
            ])
        }
        Err(e) => Err(io::Error::from(e)),
    }
}

/// Polls up to 3 file descriptors simultaneously for readability (`POLLIN | POLLHUP`),
/// returning a `[bool; 3]` readiness mask and propagating `POLLERR | POLLNVAL` on fd 0.
pub fn poll_three_fds(
    fd0: BorrowedFd<'_>,
    fd1: BorrowedFd<'_>,
    fd2: BorrowedFd<'_>,
    timeout: Duration,
) -> io::Result<[bool; 3]> {
    let ms = if timeout.is_zero() {
        0u16
    } else {
        u16::try_from(timeout.as_millis().max(1)).unwrap_or(u16::MAX)
    };
    let mut fds = [
        PollFd::new(fd0, PollFlags::POLLIN),
        PollFd::new(fd1, PollFlags::POLLIN),
        PollFd::new(fd2, PollFlags::POLLIN),
    ];
    match nix::poll::poll(&mut fds, PollTimeout::from(ms)) {
        Ok(0) | Err(nix::errno::Errno::EINTR) => Ok([false, false, false]),
        Ok(_) => {
            let r0 = fds[0].revents().unwrap_or(PollFlags::empty());
            if r0.intersects(PollFlags::POLLERR | PollFlags::POLLNVAL) {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "terminal fd reported poll error",
                ));
            }
            let r1 = fds[1].revents().unwrap_or(PollFlags::empty());
            let r2 = fds[2].revents().unwrap_or(PollFlags::empty());
            Ok([
                r0.intersects(PollFlags::POLLIN | PollFlags::POLLHUP),
                r1.intersects(PollFlags::POLLIN | PollFlags::POLLHUP),
                r2.intersects(PollFlags::POLLIN | PollFlags::POLLHUP),
            ])
        }
        Err(e) => Err(io::Error::from(e)),
    }
}

fn make_nonblocking_cloexec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let (read_fd, write_fd) = nix::unistd::pipe().map_err(io::Error::from)?;
    for fd in [&read_fd, &write_fd] {
        let _ = fcntl(fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC));
        let _ = fcntl(fd, FcntlArg::F_SETFL(OFlag::O_NONBLOCK));
    }
    Ok((read_fd, write_fd))
}

/// Non-blocking self-pipe allowing background worker threads to wake the main
/// interactive `poll()` loop with zero sleeps.
pub struct WakePipe {
    read_fd: OwnedFd,
    write_fd: OwnedFd,
}

impl WakePipe {
    pub fn new() -> io::Result<Self> {
        let (read_fd, write_fd) = make_nonblocking_cloexec_pipe()?;
        Ok(Self { read_fd, write_fd })
    }

    #[must_use]
    pub fn read_fd(&self) -> BorrowedFd<'_> {
        self.read_fd.as_fd()
    }

    /// Clones the write end for a worker thread.
    pub fn clone_writer(&self) -> io::Result<WakeWriter> {
        Ok(WakeWriter {
            write_fd: self.write_fd.try_clone()?,
        })
    }

    /// Drains all coalesced wakeup bytes from the pipe.
    pub fn drain(&self) {
        let mut buf = [0u8; 64];
        while matches!(nix::unistd::read(&self.read_fd, &mut buf), Ok(n) if n > 0) {}
    }
}

/// Sendable wakeup handle used by worker threads to unblock `poll_three_fds`.
pub struct WakeWriter {
    write_fd: OwnedFd,
}

impl WakeWriter {
    pub fn wake(&self) {
        let _ = nix::unistd::write(&self.write_fd, &[1u8]);
    }
}

/// Signals delivered to the interactive terminal viewer via [`SignalPipe`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InteractiveSignal {
    Winch,
    Int,
    Term,
    Hup,
    Tstp,
    Cont,
}

static SIGNAL_PIPE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

extern "C" fn interactive_signal_handler(sig: nix::libc::c_int) {
    let fd = SIGNAL_PIPE_WRITE_FD.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    let tag: u8 = match sig {
        nix::libc::SIGWINCH => b'W',
        nix::libc::SIGINT => b'I',
        nix::libc::SIGTERM => b'T',
        nix::libc::SIGHUP => b'H',
        nix::libc::SIGTSTP => b'Z',
        nix::libc::SIGCONT => b'C',
        _ => return,
    };
    #[expect(
        unsafe_code,
        reason = "async-signal-safe 1-byte write to nonblocking self-pipe inside signal handler"
    )]
    // SAFETY: `write(2)` is POSIX async-signal-safe, `fd` is an open nonblocking pipe fd,
    // and `&raw const tag` points to 1 readable byte on the stack.
    let _ = unsafe { nix::libc::write(fd, (&raw const tag).cast(), 1) };
}

/// RAII self-pipe receiving `SIGWINCH`, `SIGINT`, `SIGTERM`, `SIGHUP`, `SIGTSTP`, and `SIGCONT`
/// without spawning threads or blocking inside signal handlers.
pub struct SignalPipe {
    read_fd: OwnedFd,
    _write_fd: OwnedFd,
    prev: [(Signal, SigAction); 6],
}

impl SignalPipe {
    pub fn install() -> io::Result<Self> {
        let (read_fd, write_fd) = make_nonblocking_cloexec_pipe()?;
        let write_raw = write_fd.as_raw_fd();
        SIGNAL_PIPE_WRITE_FD.store(write_raw, Ordering::SeqCst);

        let action = SigAction::new(
            SigHandler::Handler(interactive_signal_handler),
            SaFlags::SA_RESTART,
            SigSet::empty(),
        );
        let sigs = [
            Signal::SIGWINCH,
            Signal::SIGINT,
            Signal::SIGTERM,
            Signal::SIGHUP,
            Signal::SIGTSTP,
            Signal::SIGCONT,
        ];
        let mut prev_list = Vec::with_capacity(6);
        for sig in sigs {
            #[expect(
                unsafe_code,
                reason = "sigaction installs an async-signal-safe self-pipe writer"
            )]
            // SAFETY: `interactive_signal_handler` performs only async-signal-safe atomic load + write(2).
            let old = unsafe { signal::sigaction(sig, &action) }.map_err(io::Error::from)?;
            prev_list.push((sig, old));
        }
        let Ok(prev) = <[_; 6]>::try_from(prev_list) else {
            return Err(io::Error::other("unexpected signal table length"));
        };
        Ok(Self {
            read_fd,
            _write_fd: write_fd,
            prev,
        })
    }

    #[must_use]
    pub fn read_fd(&self) -> BorrowedFd<'_> {
        self.read_fd.as_fd()
    }

    /// Reads all queued signals from the self-pipe without blocking.
    pub fn drain_signals(&self) -> Vec<InteractiveSignal> {
        let mut out = Vec::new();
        let mut buf = [0u8; 64];
        loop {
            match nix::unistd::read(&self.read_fd, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    for &b in buf.get(..n).unwrap_or(&[]) {
                        match b {
                            b'W' => out.push(InteractiveSignal::Winch),
                            b'I' => out.push(InteractiveSignal::Int),
                            b'T' => out.push(InteractiveSignal::Term),
                            b'H' => out.push(InteractiveSignal::Hup),
                            b'Z' => out.push(InteractiveSignal::Tstp),
                            b'C' => out.push(InteractiveSignal::Cont),
                            _ => {}
                        }
                    }
                }
            }
        }
        out
    }

    /// Suspends the process via default `SIGTSTP` after the caller has restored
    /// cooked `termios` and left alt-screen, then re-arms our `SIGTSTP` handler
    /// once resumed by `SIGCONT`.
    pub fn suspend_self() -> io::Result<()> {
        let dfl = SigAction::new(SigHandler::SigDfl, SaFlags::empty(), SigSet::empty());
        let handler = SigAction::new(
            SigHandler::Handler(interactive_signal_handler),
            SaFlags::SA_RESTART,
            SigSet::empty(),
        );
        #[expect(
            unsafe_code,
            reason = "temporarily reset SIGTSTP to SIG_DFL so raise(SIGTSTP) stops cleanly"
        )]
        // SAFETY: `SIG_DFL` and `interactive_signal_handler` are valid signal dispositions.
        unsafe {
            signal::sigaction(Signal::SIGTSTP, &dfl).map_err(io::Error::from)?;
            signal::raise(Signal::SIGTSTP).map_err(io::Error::from)?;
            signal::sigaction(Signal::SIGTSTP, &handler).map_err(io::Error::from)?;
        }
        Ok(())
    }
}

impl Drop for SignalPipe {
    fn drop(&mut self) {
        SIGNAL_PIPE_WRITE_FD.store(-1, Ordering::SeqCst);
        for &(sig, ref old) in &self.prev {
            #[expect(
                unsafe_code,
                reason = "restores previous process signal dispositions on guard drop"
            )]
            // SAFETY: `old` was returned by `sigaction` during `install()`.
            let _ = unsafe { signal::sigaction(sig, old) };
        }
    }
}

/// Returns the current process's peak resident set size in bytes via `getrusage`.
#[must_use]
pub fn current_peak_rss_bytes() -> Option<u64> {
    let usage = nix::sys::resource::getrusage(nix::sys::resource::UsageWho::RUSAGE_SELF).ok()?;
    let raw = u64::try_from(usage.max_rss()).ok()?;
    // macOS `ru_maxrss` is bytes; Linux `ru_maxrss` is KiB.
    #[cfg(target_os = "macos")]
    {
        Some(raw)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(raw.saturating_mul(1024))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawned_helper_command_clears_ambient_capabilities() {
        #[cfg(target_os = "linux")]
        {
            let output = command("sh")
                .args(["-c", "grep -E '^(CapAmb|CapEff):' /proc/self/status"])
                .output()
                .expect("spawn sh via sys::command");
            assert!(output.status.success(), "{output:?}");
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(
                text.lines().any(|line| line.starts_with("CapAmb:")
                    && line.trim_end().ends_with("0000000000000000")),
                "CapAmb must be cleared: {text}"
            );
            assert!(
                text.lines().any(|line| line.starts_with("CapEff:")
                    && line.trim_end().ends_with("0000000000000000")),
                "CapEff must be cleared: {text}"
            );
        }
        #[cfg(not(target_os = "linux"))]
        {
            let status = command("sh")
                .args(["-c", "true"])
                .status()
                .expect("spawn sh via sys::command");
            assert!(status.success());
        }
    }
}
