//! Launch-time `CPython` 3.12/3.13 agent bootstrap via `PYTHONPATH` `sitecustomize.py` and a FIFO.
//!
//! `CPython` 3.14 provides `sys.remote_exec`, but 3.12 and 3.13 need a launch-time hook to load
//! the debugger agent without injecting shellcode.

use std::ffi::OsString;
use std::io::{Read as _, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::ProcessId;

const SITECUSTOMIZE: &str = microscope_lang_python::LAUNCH_SCRIPT;

const WAKE: &str = "MICROSCOPE_PYTHON_WAKE";
const ORIGINAL_PATH: &str = "MICROSCOPE_PYTHON_PATH";

const FOLLOW: &str = "MICROSCOPE_PYTHON_FOLLOW";

const MAX_REQUEST: usize = 4096;

fn problem(error: impl std::fmt::Display) -> Arc<str> {
    format!("the Python launch bootstrap failed: {error}").into()
}

#[derive(Debug)]
pub struct PythonLaunch {
    directory: PathBuf,
    channel: std::fs::File,

    member: Option<PathBuf>,
}

impl PythonLaunch {
    pub(crate) fn prepare(
        _executable: &Path,
        environment: &mut Vec<(OsString, Option<OsString>)>,
        follows: bool,
    ) -> Result<Option<Self>, Arc<str>> {
        let launch = Self::create()?;
        let set = environment
            .iter()
            .rev()
            .find(|(name, _)| name == "PYTHONPATH")
            .map_or_else(
                || std::env::var_os("PYTHONPATH"),
                |(_, value)| value.clone(),
            );
        let mut path = launch.directory.as_os_str().to_owned();
        let mut original = OsString::from("0");
        if let Some(set) = set {
            if !set.is_empty() {
                path.push(":");
                path.push(&set);
            }
            original = OsString::from("1");
            original.push(&set);
        }

        environment.push(("PYTHONPATH".into(), Some(path)));
        environment.push((ORIGINAL_PATH.into(), Some(original)));
        environment.push((
            WAKE.into(),
            Some(launch.directory.join("wake").into_os_string()),
        ));
        if follows {
            environment.push((FOLLOW.into(), Some("1".into())));
        }

        Ok(Some(launch))
    }

    /// Attaches a followed child interpreter to its ancestor's bootstrap directory using a
    /// per-PID `wake-<pid>` FIFO so each process gets its own request channel.
    pub(crate) fn join(_executable: &Path, pid: ProcessId) -> Result<Option<Self>, Arc<str>> {
        let Ok(environment) = crate::backend::process_environ(pid) else {
            return Ok(None);
        };
        let prefix = format!("{WAKE}=");
        let Some(wake) = environment
            .split(|&byte| byte == 0)
            .find_map(|entry| entry.strip_prefix(prefix.as_bytes()))
            .map(|path| PathBuf::from(std::ffi::OsStr::from_bytes(path)))
        else {
            return Ok(None);
        };
        let directory = wake
            .parent()
            .filter(|directory| directory.parent() == Some(Path::new("/tmp")))
            .filter(|directory| {
                directory.file_name().is_some_and(|name| {
                    name.to_string_lossy()
                        .starts_with(microscope_lang_python::BOOTSTRAP_DIRECTORY_PREFIX)
                })
            })
            .ok_or("the interpreter's bootstrap variables do not name microscope's directory")?
            .to_owned();

        if !crate::backend::validate_private_dir(&directory).map_err(problem)? {
            return Err("the Python launch directory is not private to the debugger".into());
        }

        let member = directory.join(format!("wake-{}", pid.get()));
        crate::backend::mkfifo_0600(&member).map_err(problem)?;
        let channel: OwnedFd = match crate::backend::open_fifo_rdwr_nonblock_nofollow(&member) {
            Ok(channel) => channel,
            Err(error) => {
                let _ = std::fs::remove_file(&member);
                return Err(problem(error));
            }
        };

        Ok(Some(Self {
            directory,
            channel: channel.into(),
            member: Some(member),
        }))
    }

    pub(super) fn create() -> Result<Self, Arc<str>> {
        let parent = Path::new("/tmp");
        crate::backend::cleanup_stale_microscope_dirs(parent);
        let mut random = [0; 16];

        std::fs::File::open("/dev/urandom")
            .and_then(|mut file| file.read_exact(&mut random))
            .map_err(problem)?;

        let directory = parent.join(format!(
            "{}{:032x}",
            microscope_lang_python::BOOTSTRAP_DIRECTORY_PREFIX,
            u128::from_le_bytes(random)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .map_err(problem)?;

        let made = || -> Result<std::fs::File, Arc<str>> {
            if !crate::backend::validate_private_dir(&directory).map_err(problem)? {
                return Err("the Python launch directory is not private to the debugger".into());
            }

            std::fs::write(
                directory.join(crate::backend::OWNER_PID_FILE),
                std::process::id().to_string(),
            )
            .map_err(problem)?;
            std::fs::write(directory.join("sitecustomize.py"), SITECUSTOMIZE).map_err(problem)?;
            let wake = directory.join("wake");
            crate::backend::mkfifo_0600(&wake).map_err(problem)?;

            // Open O_RDWR so nonblocking open() does not fail with ENXIO before sitecustomize.py opens the FIFO.
            let channel: OwnedFd =
                crate::backend::open_fifo_rdwr_nonblock_nofollow(&wake).map_err(problem)?;

            Ok(channel.into())
        };

        match made() {
            Ok(channel) => Ok(Self {
                directory,
                channel,
                member: None,
            }),
            Err(reason) => {
                let _ = std::fs::remove_dir_all(&directory);
                Err(reason)
            }
        }
    }

    pub(super) fn launched(&self, pid: ProcessId) -> Result<(), Arc<str>> {
        let staged = self.directory.join("pid.new");
        std::fs::write(&staged, pid.get().to_string()).map_err(problem)?;
        std::fs::rename(&staged, self.directory.join("pid")).map_err(problem)
    }

    pub(super) fn request(&self, path: &str) -> Result<(), Arc<str>> {
        let mut line = path.as_bytes().to_vec();
        line.push(b'\n');
        if line.len() > MAX_REQUEST || path.contains('\n') || !path.starts_with('/') {
            return Err("the Python agent's script path does not fit a bootstrap request".into());
        }

        match (&self.channel).write(&line) {
            Ok(written) if written == line.len() => Ok(()),
            Ok(_) => Err("the Python launch bootstrap took only part of a request".into()),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Err(
                "the Python launch bootstrap has not read the requests before; it runs only \
                 where the interpreter imports sitecustomize from PYTHONPATH"
                    .into(),
            ),
            Err(error) => Err(problem(error)),
        }
    }

    /// Returns true if the post-exec process `pid` still carries this launch's
    /// bootstrap environment (`MICROSCOPE_PYTHON_WAKE`). Wrappers (`env`,
    /// `sh`, `uv run`) preserve it across `exec`; a Python interpreter that
    /// already consumed `sitecustomize.py` pops it unless `--follow` is active.
    pub(super) fn still_in_environment(&self, pid: ProcessId) -> bool {
        let Ok(environment) = crate::backend::process_environ(pid) else {
            return false;
        };
        let prefix = format!("{WAKE}=");
        environment
            .split(|&byte| byte == 0)
            .find_map(|entry| entry.strip_prefix(prefix.as_bytes()))
            .is_some_and(|value| {
                Path::new(std::ffi::OsStr::from_bytes(value)).parent()
                    == Some(self.directory.as_path())
            })
    }

    pub(super) fn drain(&self) {
        let mut buffer = [0; 4096];
        loop {
            match (&self.channel).read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }

    pub(super) fn withdraw(&self, path: &str) -> Result<bool, Arc<str>> {
        let mut unread = Vec::new();
        let mut buffer = [0; 4096];

        loop {
            match (&self.channel).read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => unread.extend_from_slice(
                    buffer
                        .get(..read)
                        .ok_or_else(|| problem("a read returned more than its buffer holds"))?,
                ),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(problem(error)),
            }
        }

        Ok(unread
            .split(|&byte| byte == b'\n')
            .any(|line| line == path.as_bytes()))
    }
}

impl Drop for PythonLaunch {
    fn drop(&mut self) {
        let _ = match &self.member {
            Some(member) => std::fs::remove_file(member),
            None => std::fs::remove_dir_all(&self.directory),
        };
    }
}

/// Returns the CPython CLI flag (`'I'`, `'E'`, or `'S'`) if `pid` was started
/// with an option that prevents importing `sitecustomize` from `PYTHONPATH`.
pub(super) fn bootstrap_blocking_flag(pid: ProcessId) -> Option<char> {
    let cmdline = crate::backend::process_cmdline(pid).ok()?;
    blocking_flag_in_cmdline(&cmdline)
}

fn blocking_flag_in_cmdline(cmdline: &[u8]) -> Option<char> {
    let mut args = cmdline.split(|&byte| byte == 0);
    // Skip argv[0].
    args.next()?;
    let mut skip_next = false;

    for arg in args {
        if arg.is_empty() {
            continue;
        }
        if skip_next {
            skip_next = false;
            continue;
        }
        if arg == b"--" || arg == b"-" || !arg.starts_with(b"-") {
            break;
        }
        if arg.starts_with(b"--") {
            continue;
        }
        let Some(mut rest) = arg.strip_prefix(b"-") else {
            break;
        };
        while let Some((&flag, tail)) = rest.split_first() {
            match flag {
                b'c' | b'm' => return None,
                b'W' | b'X' => {
                    if tail.is_empty() {
                        skip_next = true;
                    }
                    break;
                }
                b'I' | b'E' | b'S' => return Some(char::from(flag)),
                _ => rest = tail,
            }
        }
    }

    None
}

#[cfg(test)]
mod tests;
