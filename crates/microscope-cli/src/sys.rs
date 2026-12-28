//! Host OS filesystem, socket, browser, and process adapters for `microscope-cli`.
//!
//! Isolates Linux-specific `openat2`/`/proc/self/fd`/`ADDR_NO_RANDOMIZE` and
//! Darwin `sun_path`/browser-opener differences in one file so all other
//! modules in `microscope-cli` remain free of `cfg(target_os)`.

use std::fs::{File, ReadDir};
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

#[cfg(target_os = "linux")]
use nix::fcntl::{AT_FDCWD, OFlag, OpenHow, ResolveFlag, openat2};
#[cfg(not(target_os = "linux"))]
use nix::fcntl::{OFlag, openat};
#[cfg(not(target_os = "linux"))]
use nix::sys::stat::Mode;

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
