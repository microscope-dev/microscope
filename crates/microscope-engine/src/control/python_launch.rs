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
        executable: &Path,
        environment: &mut Vec<(OsString, Option<OsString>)>,
        follows: bool,
    ) -> Result<Option<Self>, Arc<str>> {
        if !launches_bootstrapped_python(executable) {
            return Ok(None);
        }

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
    pub(crate) fn join(executable: &Path, pid: ProcessId) -> Result<Option<Self>, Arc<str>> {
        if !launches_bootstrapped_python(executable) {
            return Ok(None);
        }

        let environment = crate::backend::process_environ(pid).map_err(problem)?;
        let prefix = format!("{WAKE}=");
        let wake = environment
            .split(|&byte| byte == 0)
            .find_map(|entry| entry.strip_prefix(prefix.as_bytes()))
            .map(|path| PathBuf::from(std::ffi::OsStr::from_bytes(path)))
            .ok_or(
                "the interpreter was not started with microscope's launch bootstrap, which \
                 CPython 3.12 and 3.13 need for the Python agent; launch the program that \
                 starts it with microscope",
            )?;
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

fn launches_bootstrapped_python(executable: &Path) -> bool {
    use object::read::elf::{Dyn as _, SectionHeader as _, Sym as _};
    use object::{Object as _, ObjectSection as _, ReadRef as _};

    let Ok(file) = crate::backend::open_nonblock_read(executable) else {
        return false;
    };
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return false;
    }
    let data = object::ReadCache::new(file);
    if let Ok(parsed) = crate::debug_info::macho::parse_native_read_ref(&data)
        && matches!(parsed, object::File::MachO64(_) | object::File::MachO32(_))
    {
        if let Ok(imports) = parsed.imports()
            && imports.iter().any(|import| {
                let lib = import.library();
                [
                    b"libpython3.12".as_slice(),
                    b"libpython3.13",
                    b"Python.framework/Versions/3.12",
                    b"Python.framework/Versions/3.13",
                ]
                .iter()
                .any(|needle| memchr::memmem::find(lib, needle).is_some())
            })
        {
            return true;
        }
        return parsed
            .symbol_by_name("_Py_Version")
            .or_else(|| parsed.symbol_by_name("Py_Version"))
            .and_then(|sym| {
                use object::ObjectSymbol as _;
                let section = sym
                    .section()
                    .index()
                    .and_then(|idx| parsed.section_by_index(idx).ok())?;
                let within = usize::try_from(sym.address().checked_sub(section.address())?).ok()?;
                let bytes = section.data().ok()?.get(within..within + 4)?;
                Some(u32::from_le_bytes(bytes.try_into().ok()?))
            })
            .is_some_and(|version| {
                let version = microscope_lang_python::PyVersion(version);
                version.major() == 3 && (12..=13).contains(&version.minor())
            });
    }
    let Ok(elf) = object::read::elf::ElfFile64::<object::Endianness, _>::parse(&data) else {
        return false;
    };
    let endian = elf.endian();
    let sections = elf.elf_section_table();
    let library = sections.iter().any(|section| {
        let Ok(Some((entries, link))) = section.dynamic(endian, &data) else {
            return false;
        };
        let Ok(strings) = sections.strings(endian, &data, link) else {
            return false;
        };
        entries.iter().any(|entry| {
            entry.d_tag(endian) == object::elf::DT_NEEDED
                && entry.string(endian, strings).is_ok_and(|name| {
                    [b"libpython3.12".as_slice(), b"libpython3.13"]
                        .iter()
                        .any(|prefix| name.starts_with(prefix))
                })
        })
    });
    if library {
        return true;
    }

    super::node_launch::dynamic_symbol(&elf, &data, b"Py_Version")
        .and_then(|symbol| {
            let index = symbol.st_shndx(endian);
            if index == object::elf::SHN_UNDEF || index >= object::elf::SHN_LORESERVE {
                return None;
            }

            let section = elf
                .section_by_index(object::SectionIndex(usize::from(index)))
                .ok()?;
            let (offset, _) = section.file_range()?;
            let within = symbol.st_value(endian).checked_sub(section.address())?;
            let bytes = data.read_bytes_at(offset.checked_add(within)?, 4).ok()?;
            Some(u32::from_le_bytes(bytes.try_into().ok()?))
        })
        .is_some_and(|version| {
            let version = microscope_lang_python::PyVersion(version);
            version.major() == 3 && (12..=13).contains(&version.minor())
        })
}

#[cfg(test)]
mod tests;
