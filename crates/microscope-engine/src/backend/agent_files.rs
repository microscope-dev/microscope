//! Shared Unix staging and wake-FIFO engine for runtime agents (`backend::linux`
//! and `backend::macos`).
//!
//! Manages a private `0o700` `.microscope-<32hex>` directory holding `owner.pid`,
//! the agent shared library (`hook.so` / `hook.dylib`), a non-blocking `wake`
//! FIFO, and per-generation bootstrap scripts (`agent-<gen>.py`). Every file
//! operation uses `openat`/`fstatat` with `O_NOFOLLOW` and checks
//! `(st_dev, st_ino)` ownership and sticky-bit/UID invariants to resist TOCTOU
//! races and avoid removing files the target may still execute.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::sync::Arc;

use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::stat::{FileStat, Mode, SFlag, fstat, fstatat, mkdirat};
use nix::unistd::{UnlinkatFlags, unlinkat};

use crate::ThreadId;
use crate::target::traits::AgentFiles;

pub const DIRECTORY_FLAGS: OFlag = OFlag::O_DIRECTORY.union(OFlag::O_CLOEXEC);

#[derive(Debug)]
enum State {
    Open,
    Closing,
    Closed,
}

#[cfg(target_os = "macos")]
#[allow(
    clippy::cast_lossless,
    reason = "const widening from u32 to u64 for Identity::of on macOS"
)]
const fn stat_dev(stat: &FileStat) -> u64 {
    stat.st_dev.cast_unsigned() as u64
}

#[cfg(not(target_os = "macos"))]
const fn stat_dev(stat: &FileStat) -> u64 {
    stat.st_dev
}

#[allow(
    clippy::useless_conversion,
    reason = "st_mode is u16 on macOS and u32 on Linux"
)]
fn stat_mode(stat: &FileStat) -> u32 {
    u32::from(stat.st_mode)
}

#[allow(
    clippy::useless_conversion,
    reason = "st_nlink is u16 on macOS and u64 on Linux"
)]
fn stat_nlink(stat: &FileStat) -> u64 {
    u64::from(stat.st_nlink)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Identity {
    device: u64,
    inode: u64,
}

impl Identity {
    pub const fn of(stat: &FileStat) -> Self {
        Self {
            device: stat_dev(stat),
            inode: stat.st_ino,
        }
    }
}

pub fn problem(label: &str, error: impl std::fmt::Display) -> Arc<str> {
    format!("{label} agent file operation failed: {error}").into()
}

pub fn trusted_parent(stat: &FileStat, own: u32) -> Result<(), Arc<str>> {
    let mode = stat_mode(stat);
    if (stat.st_uid != 0 && stat.st_uid != own) || (mode & 0o022 != 0 && mode & 0o1000 == 0) {
        return Err("the target's agent parent directory has an untrusted owner or is writable by other users without the sticky bit".into());
    }
    Ok(())
}

pub fn private_directory(stat: &FileStat, own: u32) -> Result<(), Arc<str>> {
    if stat.st_uid != own || stat_mode(stat) & 0o777 != 0o700 {
        return Err("the target's agent directory must be owned by the debugger with private 0700 permissions".into());
    }
    Ok(())
}

/// Platform hooks supplying mount-namespace / parent-dir and FIFO creation
/// details to [`UnixAgentFiles`].
pub trait AgentFilesHooks: std::fmt::Debug + Send {
    fn label(&self) -> &'static str;
    fn library_name(&self) -> &'static str;
    fn library_mode(&self) -> u32;
    fn cleanup_root(&self) -> &Path;
    fn target_parent_prefix(&self) -> &str;
    fn open_parent(&self) -> Result<OwnedFd, Arc<str>>;
    fn validate(&self, parent: &OwnedFd, directory: &OwnedFd, name: &str) -> Result<(), Arc<str>>;
    fn create_wake_fifo(&self, directory: &OwnedFd, name: &str) -> Result<(), Arc<str>>;
    fn anchor(
        &mut self,
        thread: ThreadId,
        parent: &OwnedFd,
        directory: &OwnedFd,
        name: &str,
    ) -> Result<(), Arc<str>>;
}

#[derive(Debug)]
pub struct UnixAgentFiles<H: AgentFilesHooks> {
    hooks: H,
    parent: OwnedFd,
    directory: OwnedFd,
    name: String,
    library: String,
    wake_fd: Option<std::fs::File>,
    owned: BTreeMap<String, Option<Identity>>,
    scripts: BTreeMap<u64, String>,
    state: State,
}

impl<H: AgentFilesHooks> UnixAgentFiles<H> {
    pub fn new(hooks: H, library: &[u8]) -> Result<Self, Arc<str>> {
        crate::backend::cleanup_stale_microscope_dirs(hooks.cleanup_root());
        let mut files = Self::new_directory(hooks)?;
        let owner_pid = std::process::id().to_string();
        let lib_name = files.hooks.library_name();
        let lib_mode = files.hooks.library_mode();
        if let Err(reason) = files
            .write_with_mode(crate::backend::OWNER_PID_FILE, owner_pid.as_bytes(), 0o600)
            .and_then(|()| files.write_with_mode(lib_name, library, lib_mode))
            .and_then(|()| files.create_wake_fifo())
        {
            return Err(match files.close() {
                Ok(()) => reason,
                Err(cleanup) => {
                    format!("{reason}; cleaning up the failed installation also failed: {cleanup}")
                        .into()
                }
            });
        }

        Ok(files)
    }

    pub fn new_directory(hooks: H) -> Result<Self, Arc<str>> {
        let label = hooks.label();
        let parent = hooks.open_parent()?;

        let mut random = [0_u8; 16];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut file| file.read_exact(&mut random))
            .map_err(|e| problem(label, e))?;

        let name = format!(
            "{}{:032x}",
            microscope_lang_python::SCRIPT_DIRECTORY_PREFIX,
            u128::from_le_bytes(random)
        );
        mkdirat(&parent, name.as_str(), Mode::S_IRWXU).map_err(|e| problem(label, e))?;

        let directory = match openat(
            &parent,
            name.as_str(),
            DIRECTORY_FLAGS | OFlag::O_NOFOLLOW,
            Mode::empty(),
        ) {
            Ok(directory) => directory,
            Err(error) => {
                let cleanup = unlinkat(&parent, name.as_str(), UnlinkatFlags::RemoveDir);
                return Err(match cleanup {
                    Ok(()) => problem(label, error),
                    Err(cleanup) => problem(
                        label,
                        format!("{error}; removing the new directory also failed: {cleanup}"),
                    ),
                });
            }
        };

        let library = format!(
            "{}/{name}/{}",
            hooks.target_parent_prefix(),
            hooks.library_name()
        );
        let files = Self {
            hooks,
            parent,
            directory,
            name,
            library,
            wake_fd: None,
            owned: BTreeMap::new(),
            scripts: BTreeMap::new(),
            state: State::Open,
        };
        files.validate()?;

        Ok(files)
    }

    fn err(&self, error: impl std::fmt::Display) -> Arc<str> {
        problem(self.hooks.label(), error)
    }

    fn validate(&self) -> Result<(), Arc<str>> {
        if !matches!(self.state, State::Open) {
            return Err(format!(
                "the {} agent file owner is closing or closed",
                self.hooks.label()
            )
            .into());
        }
        self.hooks
            .validate(&self.parent, &self.directory, &self.name)
    }

    pub fn write_with_mode(&mut self, name: &str, bytes: &[u8], mode: u32) -> Result<(), Arc<str>> {
        self.write_owned_with_mode(name, mode, |file| file.write_all(bytes))
    }

    fn create_wake_fifo(&mut self) -> Result<(), Arc<str>> {
        self.hooks.create_wake_fifo(&self.directory, &self.name)?;
        self.owned.insert("wake".to_owned(), None);
        let stat = fstatat(&self.directory, "wake", AtFlags::AT_SYMLINK_NOFOLLOW)
            .map_err(|e| self.err(e))?;
        self.owned
            .insert("wake".to_owned(), Some(Identity::of(&stat)));
        let fd = openat(
            &self.directory,
            "wake",
            OFlag::O_RDWR | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|e| self.err(e))?;
        self.wake_fd = Some(std::fs::File::from(fd));
        Ok(())
    }

    pub fn write_owned_with_mode(
        &mut self,
        name: &str,
        mode: u32,
        write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
    ) -> Result<(), Arc<str>> {
        let fd = openat(
            &self.directory,
            name,
            OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::S_IRUSR | Mode::S_IWUSR,
        )
        .map_err(|e| self.err(e))?;

        self.owned.insert(name.to_owned(), None);
        let identity = Identity::of(&fstat(&fd).map_err(|e| self.err(e))?);
        self.owned.insert(name.to_owned(), Some(identity));

        let mut file = std::fs::File::from(fd);
        let written = file
            .set_permissions(std::fs::Permissions::from_mode(mode))
            .and_then(|()| write(&mut file))
            .and_then(|()| file.sync_all());

        let closed = nix::unistd::close(file).map_err(std::io::Error::from);
        if let Err(error) = written.and(closed) {
            let reason = self.err(error);
            if let Err(cleanup) = self.remove_owned(name) {
                return Err(format!(
                    "{reason}; removing its incomplete file also failed: {cleanup}"
                )
                .into());
            }
            return Err(reason);
        }
        Ok(())
    }

    fn remove_directory(&mut self) -> Result<(), Arc<str>> {
        let held = fstat(&self.directory).map_err(|e| self.err(e))?;
        match fstatat(
            &self.parent,
            self.name.as_str(),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        ) {
            Ok(named) if Identity::of(&held) != Identity::of(&named) => {
                return Err(
                    "the agent directory was replaced; refusing to remove another directory".into(),
                );
            }
            Ok(_) => {}
            Err(Errno::ENOENT) => return self.directory_already_absent(),
            Err(error) => return Err(self.err(error)),
        }

        match unlinkat(&self.parent, self.name.as_str(), UnlinkatFlags::RemoveDir) {
            Ok(()) => {
                self.state = State::Closed;
                Ok(())
            }
            Err(Errno::ENOENT) => self.directory_already_absent(),
            Err(Errno::ENOTEMPTY) => Err(self.err(format!(
                "agent directory {} contains entries this owner did not create; they were retained",
                self.name
            ))),
            Err(error) => Err(self.err(error)),
        }
    }

    fn directory_already_absent(&mut self) -> Result<(), Arc<str>> {
        if stat_nlink(&fstat(&self.directory).map_err(|e| self.err(e))?) != 0 {
            return Err(
                "the agent directory was renamed; its new path is unknown and cannot be cleaned up"
                    .into(),
            );
        }
        self.state = State::Closed;
        Ok(())
    }

    fn remove_owned(&mut self, name: &str) -> Result<(), Arc<str>> {
        let Some(expected) = self.owned.get(name).copied() else {
            return Ok(());
        };
        match fstatat(&self.directory, name, AtFlags::AT_SYMLINK_NOFOLLOW) {
            Err(Errno::ENOENT) => {
                self.owned.remove(name);
                return Ok(());
            }
            Err(error) => return Err(self.err(error)),
            Ok(stat) if expected != Some(Identity::of(&stat)) => {
                return Err(format!(
                    "the identity of owned agent file {name} is unknown or changed; refusing to remove it"
                )
                .into());
            }
            Ok(_) => {}
        }

        match unlinkat(&self.directory, name, UnlinkatFlags::NoRemoveDir) {
            Ok(()) | Err(Errno::ENOENT) => {
                self.owned.remove(name);
                Ok(())
            }
            Err(error) => Err(self.err(error)),
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    pub fn scripts_is_empty(&self) -> bool {
        self.scripts.is_empty()
    }

    #[cfg(all(test, target_os = "linux"))]
    pub fn clear_scripts(&mut self) {
        self.scripts.clear();
    }

    #[cfg(all(test, target_os = "linux"))]
    pub fn insert_owned_unknown(&mut self, name: String) {
        self.owned.insert(name, None);
    }

    #[cfg(all(test, target_os = "linux"))]
    pub const fn parent_fd(&self) -> &OwnedFd {
        &self.parent
    }
}

impl<H: AgentFilesHooks> AgentFiles for UnixAgentFiles<H> {
    fn library(&self) -> Result<&str, Arc<str>> {
        self.validate()?;
        Ok(&self.library)
    }

    fn script(&mut self, generation: u64, source: &str) -> Result<String, Arc<str>> {
        self.validate()?;
        if !self.scripts.is_empty() {
            return Err("the previous Python agent script has not been acknowledged".into());
        }

        let lib_name = self.hooks.library_name();
        for name in self.owned.clone().into_keys().filter(|name| {
            name != lib_name && name != "wake" && name != crate::backend::OWNER_PID_FILE
        }) {
            self.remove_owned(&name)?;
        }

        let name = microscope_lang_python::script_name(generation);
        self.write_with_mode(&name, source.as_bytes(), 0o600)?;
        let path = format!("{}/{}/{name}", self.hooks.target_parent_prefix(), self.name);
        debug_assert!(microscope_lang_python::is_script_filename(&path));
        self.scripts.insert(generation, name);
        Ok(path)
    }

    fn anchor(&mut self, thread: ThreadId) -> Result<(), Arc<str>> {
        if !matches!(self.state, State::Open) {
            return Err(format!(
                "the {} agent file owner is closing or closed",
                self.hooks.label()
            )
            .into());
        }
        self.hooks
            .anchor(thread, &self.parent, &self.directory, &self.name)
    }

    fn acknowledge(&mut self, generation: u64) -> Result<(), Arc<str>> {
        if let Some(name) = self.scripts.remove(&generation) {
            self.remove_owned(&name)?;
        }
        Ok(())
    }

    fn wake_byte(&self, byte: u8) {
        if let Some(mut fd) = self.wake_fd.as_ref() {
            let _ = fd.write(&[byte]);
        }
    }

    fn wake_pause(&self) -> bool {
        let Some(mut fd) = self.wake_fd.as_ref() else {
            return false;
        };
        fd.write(b"p").is_ok()
    }

    fn init_error(&self) -> Option<Arc<str>> {
        let fd = openat(
            &self.directory,
            "init-error.txt",
            OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
            Mode::empty(),
        )
        .ok()?;
        let mut file = std::fs::File::from(fd);
        let mut buf = [0_u8; 4096];
        let n = file.read(&mut buf).ok()?;
        let text = std::str::from_utf8(buf.get(..n)?).ok()?.trim();
        (!text.is_empty()).then(|| Arc::from(text))
    }

    fn close(&mut self) -> Result<(), Arc<str>> {
        if matches!(self.state, State::Closed) {
            return Ok(());
        }
        if !self.scripts.is_empty() {
            return Err("preserving Python agent files: a request is still unacknowledged".into());
        }

        self.state = State::Closing;
        // Close our O_RDWR wake FIFO handle first so any live agent observes
        // immediate EOF on its reader fd and disarms cleanly.
        self.wake_fd = None;
        if let Ok(stat) = fstatat(
            &self.directory,
            "init-error.txt",
            AtFlags::AT_SYMLINK_NOFOLLOW,
        ) && SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT == SFlag::S_IFREG
        {
            let _ = unlinkat(
                &self.directory,
                "init-error.txt",
                UnlinkatFlags::NoRemoveDir,
            );
        }
        let mut problems = Vec::new();
        for name in self.owned.clone().into_keys() {
            if let Err(reason) = self.remove_owned(&name) {
                problems.push(reason.to_string());
            }
        }
        if problems.is_empty()
            && let Err(reason) = self.remove_directory()
        {
            problems.push(reason.to_string());
        }

        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; ").into())
        }
    }

    fn close_after_target_exit(&mut self) -> Result<(), Arc<str>> {
        self.scripts.clear();
        self.close()
    }
}

impl<H: AgentFilesHooks> Drop for UnixAgentFiles<H> {
    fn drop(&mut self) {
        let result = self.close();
        if result.is_err() {
            record!("agent file owner {}: {result:?}", self.library);
        }
    }
}
