//! Linux `/proc/<pid>/root/tmp` mount-namespace hooks for [`UnixAgentFiles`].

use std::os::fd::OwnedFd;
use std::path::Path;
use std::sync::Arc;

use nix::fcntl::{OFlag, open, openat};
use nix::sys::stat::{Mode, fstat};
use nix::sys::statvfs::{FsFlags, fstatvfs};
use nix::unistd::Pid;

use crate::ThreadId;
use crate::backend::agent_files::{
    AgentFilesHooks, DIRECTORY_FLAGS, Identity, UnixAgentFiles, private_directory, problem,
    trusted_parent,
};
pub(super) use crate::target::traits::AgentFiles;

const LABEL: &str = "Python";

#[derive(Debug)]
struct LinuxHooks {
    process: OwnedFd,
}

impl LinuxHooks {
    fn new(pid: Pid) -> Result<Self, Arc<str>> {
        let process = open(
            format!("/proc/{pid}").as_str(),
            DIRECTORY_FLAGS,
            Mode::empty(),
        )
        .map_err(|e| problem(LABEL, e))?;
        Ok(Self { process })
    }
}

impl AgentFilesHooks for LinuxHooks {
    fn label(&self) -> &'static str {
        LABEL
    }

    fn library_name(&self) -> &'static str {
        "hook.so"
    }

    fn library_mode(&self) -> u32 {
        0o600
    }

    fn cleanup_root(&self) -> &Path {
        Path::new("/tmp")
    }

    #[expect(
        clippy::unnecessary_literal_bound,
        reason = "trait returns &str so macOS can borrow its canonicalized parent path"
    )]
    fn target_parent_prefix(&self) -> &str {
        "/tmp"
    }

    fn open_parent(&self) -> Result<OwnedFd, Arc<str>> {
        credentials(&self.process)?;
        let root = openat(&self.process, "root", DIRECTORY_FLAGS, Mode::empty())
            .map_err(|e| problem(LABEL, e))?;
        let parent = openat(
            &root,
            "tmp",
            DIRECTORY_FLAGS | OFlag::O_NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|e| problem(LABEL, e))?;
        trusted_parent(
            &fstat(&parent).map_err(|e| problem(LABEL, e))?,
            rustix::process::geteuid().as_raw(),
        )?;
        executable_mount(fstatvfs(&parent).map_err(|e| problem(LABEL, e))?.flags())?;
        Ok(parent)
    }

    fn validate(&self, parent: &OwnedFd, directory: &OwnedFd, name: &str) -> Result<(), Arc<str>> {
        credentials(&self.process)?;
        let root = openat(&self.process, "root", DIRECTORY_FLAGS, Mode::empty())
            .map_err(|e| problem(LABEL, e))?;
        let current_parent = openat(
            &root,
            "tmp",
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
                return Err("the target's root or agent directory changed; its agent paths are no longer valid".into());
            }
        }

        let own = rustix::process::geteuid().as_raw();
        trusted_parent(&fstat(&current_parent).map_err(|e| problem(LABEL, e))?, own)?;
        private_directory(
            &fstat(&current_directory).map_err(|e| problem(LABEL, e))?,
            own,
        )?;
        executable_mount(
            fstatvfs(&current_directory)
                .map_err(|e| problem(LABEL, e))?
                .flags(),
        )
    }

    fn create_wake_fifo(&self, directory: &OwnedFd, _name: &str) -> Result<(), Arc<str>> {
        nix::unistd::mkfifoat(directory, "wake", Mode::S_IRUSR | Mode::S_IWUSR)
            .map_err(|e| problem(LABEL, e))
    }

    fn anchor(
        &mut self,
        thread: ThreadId,
        parent: &OwnedFd,
        directory: &OwnedFd,
        name: &str,
    ) -> Result<(), Arc<str>> {
        let process = open(
            format!("/proc/{}", thread.get()).as_str(),
            DIRECTORY_FLAGS,
            Mode::empty(),
        )
        .map_err(|e| problem(LABEL, e))?;
        let previous = std::mem::replace(&mut self.process, process);
        let validated = self.validate(parent, directory, name);
        if validated.is_err() {
            self.process = previous;
        }
        validated
    }
}

pub(super) fn create(pid: Pid, library: &[u8]) -> Result<Box<dyn AgentFiles>, Arc<str>> {
    Ok(Box::new(UnixAgentFiles::new(
        LinuxHooks::new(pid)?,
        library,
    )?))
}

fn credentials(process: &OwnedFd) -> Result<(), Arc<str>> {
    let (effective, filesystem) =
        super::proc_status::effective_uids(process).map_err(|e| problem(LABEL, e))?;
    let own = rustix::process::geteuid().as_raw();
    if effective != own || filesystem != own {
        return Err("the target's effective or filesystem user differs from the debugger's; private agent files would be unreadable".into());
    }
    Ok(())
}

fn executable_mount(flags: FsFlags) -> Result<(), Arc<str>> {
    if flags.contains(FsFlags::ST_NOEXEC) {
        return Err(
            "the target's agent directory is mounted noexec; its hook library cannot be loaded"
                .into(),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    type Files = UnixAgentFiles<LinuxHooks>;

    #[test]
    fn artifacts_are_private_acknowledged_and_removed_with_their_owner() {
        let pid = Pid::from_raw(i32::try_from(std::process::id()).expect("pid"));
        let mut files = create(pid, b"library").expect("private files");
        let library = std::path::PathBuf::from(files.library().expect("target-visible library"));
        let directory = library.parent().expect("directory").to_owned();
        assert_eq!(std::fs::metadata(&directory).unwrap().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(&library).unwrap().mode() & 0o777, 0o600);
        let script = std::path::PathBuf::from(files.script(1, "source").expect("script"));
        assert_eq!(std::fs::metadata(&script).unwrap().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read_to_string(&script).unwrap(), "source");
        assert!(
            files.script(2, "other").is_err(),
            "a pending script is never overwritten"
        );
        files.acknowledge(0).expect("stale acknowledgement");
        assert!(script.exists());
        files.acknowledge(1).expect("acknowledge");
        assert!(!script.exists());
        assert!(library.exists());
        let unacknowledged =
            std::path::PathBuf::from(files.script(2, "second").expect("next generation"));
        files
            .close_after_target_exit()
            .expect("the caller proved target exit");
        drop(files);
        assert!(!unacknowledged.exists());
        assert!(!directory.exists());
    }

    fn files() -> Files {
        UnixAgentFiles::new(LinuxHooks::new(Pid::this()).expect("hooks"), b"library")
            .expect("private target files")
    }

    #[test]
    fn an_existing_script_name_is_never_deleted_or_acknowledged() {
        let mut files = files();
        let directory = std::path::Path::new(files.library().expect("target-visible library"))
            .parent()
            .unwrap()
            .to_owned();
        let occupied = directory.join("agent-1.py");
        std::fs::write(&occupied, "someone else's file").unwrap();
        assert!(files.script(1, "new source").is_err());
        assert_eq!(
            std::fs::read_to_string(&occupied).unwrap(),
            "someone else's file"
        );
        assert!(files.scripts_is_empty());
        files.acknowledge(1).unwrap();
        assert!(occupied.exists(), "an unowned file has no acknowledgement");
        std::fs::remove_file(&occupied).unwrap();
        let retry = files
            .script(1, "retry")
            .expect("no stale pending generation");
        assert_eq!(std::fs::read_to_string(retry).unwrap(), "retry");
        files.close_after_target_exit().unwrap();
        assert!(!directory.exists());
    }

    #[test]
    fn a_partial_file_write_is_removed_and_can_be_retried() {
        let mut files = files();
        let directory = std::path::Path::new(files.library().expect("target-visible library"))
            .parent()
            .unwrap()
            .to_owned();
        let reason = files
            .write_owned_with_mode("agent-1.py", 0o600, |file| {
                file.write_all(b"partial source")?;
                Err(std::io::Error::other("injected disk-full failure"))
            })
            .expect_err("a partial write fails");
        assert!(reason.contains("injected disk-full failure"));
        assert!(!directory.join("agent-1.py").exists());
        assert!(files.scripts_is_empty());
        let path = files
            .script(1, "complete source")
            .expect("retry after failure");
        assert_eq!(std::fs::read_to_string(path).unwrap(), "complete source");
        files.close_after_target_exit().unwrap();
        assert!(!directory.exists());
    }

    #[test]
    fn a_script_symlink_is_not_followed_or_removed() {
        let mut files = files();
        let library = std::path::PathBuf::from(files.library().expect("target-visible library"));
        let link = library.parent().unwrap().join("agent-1.py");
        std::os::unix::fs::symlink(&library, &link).unwrap();
        assert!(files.script(1, "replace the library").is_err());
        assert!(link.is_symlink());
        assert_eq!(std::fs::read(&library).unwrap(), b"library");
        std::fs::remove_file(link).unwrap();
    }

    #[test]
    fn a_failed_write_and_failed_cleanup_are_both_reported() {
        let mut files = files();
        let path = std::path::Path::new(files.library().expect("target-visible library"))
            .parent()
            .unwrap()
            .join("incomplete");
        let reason = files
            .write_owned_with_mode("incomplete", 0o600, |_file| {
                std::fs::remove_file(&path)?;
                std::fs::create_dir(&path)?;
                Err(std::io::Error::other("injected write failure"))
            })
            .expect_err("write and cleanup fail");
        assert!(reason.contains("injected write failure"));
        assert!(reason.contains("removing its incomplete file also failed"));
        let next = files.script(2, "must not be published");
        if next.is_ok() {
            files.acknowledge(2).unwrap();
        }
        std::fs::remove_dir(path).unwrap();
        assert!(
            next.is_err(),
            "an unremoved incomplete file bounds further preparation"
        );
    }

    #[test]
    fn an_already_missing_script_can_still_be_acknowledged() {
        let mut files = files();
        let path = files.script(1, "source").unwrap();
        std::fs::remove_file(&path).unwrap();
        let result = files.acknowledge(1);
        let still_pending = !files.scripts_is_empty();
        files.clear_scripts();
        drop(files);
        assert!(result.is_ok(), "already absent: {result:?}");
        assert!(
            !still_pending,
            "a consumed generation no longer blocks configuration"
        );
    }

    #[test]
    fn dropping_an_owner_does_not_remove_a_request_a_live_target_can_consume() {
        let mut files = files();
        let library = std::path::PathBuf::from(files.library().expect("target-visible library"));
        let directory = library.parent().unwrap().to_owned();
        let script = std::path::PathBuf::from(files.script(1, "source").unwrap());
        drop(files);
        let retained = (script.exists(), library.exists());
        let _ = std::fs::remove_file(script);
        let _ = std::fs::remove_file(library);
        let _ = std::fs::remove_file(directory.join("wake"));
        let _ = std::fs::remove_file(directory.join(crate::backend::OWNER_PID_FILE));
        let _ = std::fs::remove_dir(&directory);
        assert!(!directory.exists(), "test artifacts were removed");
        assert_eq!(
            retained,
            (true, true),
            "there was no acknowledgement or exit proof"
        );
    }

    #[test]
    fn closing_does_not_remove_a_replacement_directory() {
        let mut files = files();
        let directory = std::path::Path::new(files.library().unwrap())
            .parent()
            .unwrap()
            .to_owned();
        let moved = directory.with_extension("moved");
        std::fs::rename(&directory, &moved).unwrap();
        std::fs::create_dir(&directory).unwrap();
        assert!(files.library().is_err());
        assert!(files.script(1, "source").is_err());
        let closed = files.close();
        let replacement_retained = directory.is_dir();
        drop(files);
        let _ = std::fs::remove_file(moved.join("hook.so"));
        let _ = std::fs::remove_file(moved.join("wake"));
        let _ = std::fs::remove_file(moved.join(crate::backend::OWNER_PID_FILE));
        let _ = std::fs::remove_dir(&moved);
        let _ = std::fs::remove_dir(&directory);
        assert!(
            !moved.exists() && !directory.exists(),
            "test artifacts were removed"
        );
        assert!(
            closed.is_err(),
            "a moved owned directory needs an explicit cleanup error"
        );
        assert!(
            replacement_retained,
            "the directory at the original name belongs to someone else"
        );
    }

    #[test]
    fn closing_refuses_pending_files_and_is_idempotent_after_acknowledgement() {
        let mut files = files();
        let library = std::path::PathBuf::from(files.library().unwrap());
        let directory = library.parent().unwrap().to_owned();
        let script = std::path::PathBuf::from(files.script(1, "source").unwrap());
        assert!(files.close().unwrap_err().contains("unacknowledged"));
        assert!(script.exists() && library.exists());
        files.acknowledge(1).unwrap();
        files.close().unwrap();
        files.close().unwrap();
        assert!(!directory.exists());
        assert!(files.library().is_err());
        assert!(files.script(2, "source").is_err());
    }

    #[test]
    fn a_library_name_never_created_by_the_owner_is_preserved() {
        let mut files =
            UnixAgentFiles::new_directory(LinuxHooks::new(Pid::this()).unwrap()).unwrap();
        let library = std::path::PathBuf::from(files.library().unwrap());
        let directory = library.parent().unwrap().to_owned();
        std::fs::write(&library, "foreign library").unwrap();
        assert!(
            files
                .write_with_mode("hook.so", b"new library", 0o600)
                .is_err()
        );
        drop(files);
        let kept = std::fs::read_to_string(&library);
        let _ = std::fs::remove_file(&library);
        let _ = std::fs::remove_dir(&directory);
        assert!(!directory.exists(), "test artifacts were removed");
        assert_eq!(kept.unwrap(), "foreign library");
    }

    #[test]
    fn a_directory_that_lost_its_private_mode_refuses_new_scripts() {
        let mut files = files();
        let directory = std::path::Path::new(files.library().unwrap())
            .parent()
            .unwrap()
            .to_owned();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o777)).unwrap();
        let prepared = files.script(1, "source");
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        if prepared.is_ok() {
            files.acknowledge(1).unwrap();
        }
        files.close().unwrap();
        assert!(
            prepared.is_err(),
            "the directory was writable by other users"
        );
    }

    #[test]
    fn acknowledging_a_script_never_deletes_a_replacement_file() {
        let mut files = files();
        let library = std::path::PathBuf::from(files.library().unwrap());
        let directory = library.parent().unwrap().to_owned();
        let script = std::path::PathBuf::from(files.script(1, "source").unwrap());
        let replacement = directory.join("replacement");
        std::fs::write(&replacement, "foreign source").unwrap();
        std::fs::rename(replacement, &script).unwrap();
        let acknowledged = files.acknowledge(1);
        let kept = std::fs::read_to_string(&script);
        let _ = std::fs::remove_file(&script);
        files.close_after_target_exit().unwrap();
        assert!(
            acknowledged.is_err(),
            "identity changed before acknowledgement"
        );
        assert_eq!(kept.unwrap(), "foreign source");
    }

    #[test]
    fn a_failed_acknowledgement_reports_its_file_rather_than_a_pending_request() {
        let mut files = files();
        let library = std::path::PathBuf::from(files.library().unwrap());
        let script = std::path::PathBuf::from(files.script(1, "source").unwrap());
        let replacement = library.parent().unwrap().join("replacement");
        std::fs::write(&replacement, "foreign source").unwrap();
        std::fs::rename(replacement, &script).unwrap();
        let acknowledged = files.acknowledge(1);
        let pending = !files.scripts_is_empty();
        let prepared = files.script(2, "must not publish");
        if prepared.is_ok() {
            files.acknowledge(2).unwrap();
        }
        let closed = files.close();
        let kept = std::fs::read_to_string(&script);
        std::fs::remove_file(&script).unwrap();
        files.close().unwrap();
        assert!(acknowledged.is_err(), "the replacement was retained");
        assert_eq!(kept.unwrap(), "foreign source");
        assert!(!pending, "the caller proved the generation consumed");
        assert!(prepared.is_err(), "the retained file bounds preparation");
        let closed = closed.unwrap_err();
        assert!(
            !closed.contains("unacknowledged"),
            "cleanup names the retained file: {closed}"
        );
    }

    #[test]
    fn the_owner_outlives_the_thread_it_was_created_for() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let worker = std::thread::spawn(move || {
            sender
                .send(rustix::thread::gettid().as_raw_nonzero())
                .unwrap();
            let _ = wait.recv();
        });
        let thread = Pid::from_raw(receiver.recv().unwrap().get());
        let mut files = UnixAgentFiles::new(LinuxHooks::new(thread).unwrap(), b"library")
            .expect("private files");
        drop(release);
        worker.join().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::fs::read_link(format!("/proc/{thread}/root")).is_ok() {
            assert!(
                std::time::Instant::now() < deadline,
                "{thread} never exited"
            );
            std::thread::yield_now();
        }
        assert!(files.library().is_err(), "validation needs a live thread");
        assert!(files.anchor(crate::ThreadId::new(0)).is_err());
        files
            .anchor(crate::backend::linux::thread_id(Pid::this()))
            .expect("another thread of the target");
        files
            .script(1, "source")
            .expect("a script after re-anchoring");
        files.acknowledge(1).unwrap();
        files.close().unwrap();
    }

    #[test]
    fn directory_trust_requires_a_known_owner_and_safe_parent_permissions() {
        let files = files();
        let mut stat = fstat(files.parent_fd()).unwrap();
        for (owner, mode, allowed) in [
            (0, 0o1777, true),
            (1000, 0o1777, true),
            (1000, 0o755, true),
            (0, 0o3777, true),
            (1000, 0o777, false),
            (0, 0o770, false),
            (2000, 0o1777, false),
            (2000, 0o700, false),
        ] {
            stat.st_uid = owner;
            stat.st_mode = mode;
            assert_eq!(
                trusted_parent(&stat, 1000).is_ok(),
                allowed,
                "owner={owner} mode={mode:o}"
            );
        }
        for (owner, mode, allowed) in [
            (1000, 0o700, true),
            (1000, 0o2700, true),
            (1000, 0o755, false),
            (1000, 0o777, false),
            (1000, 0o600, false),
            (2000, 0o700, false),
        ] {
            stat.st_uid = owner;
            stat.st_mode = mode;
            assert_eq!(
                private_directory(&stat, 1000).is_ok(),
                allowed,
                "owner={owner} mode={mode:o}"
            );
        }
    }

    #[test]
    fn an_artifact_with_unavailable_identity_is_retained_and_bounds_preparation() {
        let mut files = files();
        let directory = std::path::Path::new(files.library().unwrap())
            .parent()
            .unwrap()
            .to_owned();
        let unknown = directory.join("unidentified.py");
        std::fs::write(&unknown, "source").unwrap();
        files.insert_owned_unknown("unidentified.py".into());
        assert!(files.script(1, "more source").is_err());
        assert!(files.close().is_err());
        assert!(unknown.exists());
        std::fs::remove_file(unknown).unwrap();
        files.close().unwrap();
        assert!(!directory.exists());
    }

    #[test]
    fn failed_cleanup_prevents_publishing_more_paths_until_close_finishes() {
        let mut files = files();
        let library = std::path::PathBuf::from(files.library().unwrap());
        let directory = library.parent().unwrap().to_owned();
        let unowned = directory.join("unowned");
        std::fs::write(&unowned, "keep this").unwrap();
        let closed = files.close();
        let library_ready = files.library().is_ok();
        let prepared = files.script(1, "must not publish");
        if prepared.is_ok() {
            files.acknowledge(1).unwrap();
        }
        std::fs::remove_file(unowned).unwrap();
        files.close().unwrap();
        assert!(closed.is_err());
        assert!(!directory.exists(), "test artifacts were removed");
        assert!(!library_ready, "cleanup already removed the library");
        assert!(
            prepared.is_err(),
            "a closing owner cannot prepare another request"
        );
    }
}
