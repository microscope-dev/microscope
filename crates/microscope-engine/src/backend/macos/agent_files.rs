//! macOS `/private/tmp` staging hooks for [`UnixAgentFiles`].

use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{Mode, fstat};

use crate::ThreadId;
use crate::backend::agent_files::{
    AgentFilesHooks, DIRECTORY_FLAGS, Identity, UnixAgentFiles, private_directory, problem,
    trusted_parent,
};
use crate::target::traits::AgentFiles;

const LABEL: &str = "macOS";

#[derive(Debug)]
struct MacosHooks {
    parent_path: PathBuf,
    parent_prefix: String,
}

impl MacosHooks {
    fn new() -> Result<Self, Arc<str>> {
        let parent_path = std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"));
        let parent_prefix = parent_path
            .to_str()
            .ok_or_else(|| Arc::<str>::from("non-UTF-8 macOS agent parent directory"))?
            .to_owned();
        Ok(Self {
            parent_path,
            parent_prefix,
        })
    }
}

impl AgentFilesHooks for MacosHooks {
    fn label(&self) -> &'static str {
        LABEL
    }

    fn library_name(&self) -> &'static str {
        "hook.dylib"
    }

    fn library_mode(&self) -> u32 {
        0o700
    }

    fn cleanup_root(&self) -> &Path {
        &self.parent_path
    }

    fn target_parent_prefix(&self) -> &str {
        &self.parent_prefix
    }

    fn open_parent(&self) -> Result<OwnedFd, Arc<str>> {
        let parent = open(
            &self.parent_path,
            DIRECTORY_FLAGS | OFlag::O_NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|e| problem(LABEL, e))?;
        trusted_parent(
            &fstat(&parent).map_err(|e| problem(LABEL, e))?,
            rustix::process::geteuid().as_raw(),
        )?;
        Ok(parent)
    }

    fn validate(&self, parent: &OwnedFd, directory: &OwnedFd, name: &str) -> Result<(), Arc<str>> {
        let current_parent = open(
            &self.parent_path,
            DIRECTORY_FLAGS | OFlag::O_NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|e| problem(LABEL, e))?;
        let current_directory = openat(
            &current_parent,
            name,
            DIRECTORY_FLAGS | OFlag::O_NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|e| problem(LABEL, e))?;

        for (held, current) in [(parent, &current_parent), (directory, &current_directory)] {
            let held = fstat(held).map_err(|e| problem(LABEL, e))?;
            let current = fstat(current).map_err(|e| problem(LABEL, e))?;
            if Identity::of(&held) != Identity::of(&current) {
                return Err(
                    "the target's agent directory changed; its agent paths are no longer valid"
                        .into(),
                );
            }
        }

        let own = rustix::process::geteuid().as_raw();
        trusted_parent(&fstat(&current_parent).map_err(|e| problem(LABEL, e))?, own)?;
        private_directory(
            &fstat(&current_directory).map_err(|e| problem(LABEL, e))?,
            own,
        )
    }

    fn create_wake_fifo(&self, _directory: &OwnedFd, name: &str) -> Result<(), Arc<str>> {
        crate::backend::mkfifo_0600(&self.parent_path.join(name).join("wake"))
            .map_err(|e| problem(LABEL, e))
    }

    fn anchor(
        &mut self,
        _thread: ThreadId,
        _parent: &OwnedFd,
        _directory: &OwnedFd,
        _name: &str,
    ) -> Result<(), Arc<str>> {
        Ok(())
    }
}

pub(super) fn create(library: &[u8]) -> Result<Box<dyn AgentFiles>, Arc<str>> {
    Ok(Box::new(UnixAgentFiles::new(MacosHooks::new()?, library)?))
}
