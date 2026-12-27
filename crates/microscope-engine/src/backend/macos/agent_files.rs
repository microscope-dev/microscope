//! Private temporary directory manager staging a runtime agent's companion
//! `hook.dylib` and per-generation bootstrap scripts on macOS.
//!
//! Places files in a `0o700` `.microscope-<32hex>` directory inside `/tmp`
//! (matching `microscope_lang_python::is_script_filename`) so the target
//! process can `dlopen` `hook.dylib` and execute `agent-<gen>.py` without
//! touching user directories.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::PathBuf;
use std::sync::Arc;

use crate::ThreadId;
use crate::target::traits::AgentFiles;

#[derive(Debug)]
struct MacosAgentFiles {
    directory: PathBuf,
    library: String,
    wake_fd: Option<fs::File>,
    scripts: BTreeMap<u64, PathBuf>,
    closed: bool,
}

fn problem(error: impl std::fmt::Display) -> Arc<str> {
    format!("macOS agent file operation failed: {error}").into()
}

fn random_hex_128() -> Result<String, Arc<str>> {
    let mut bytes = [0_u8; 16];
    let mut urandom = fs::File::open("/dev/urandom").map_err(problem)?;
    urandom.read_exact(&mut bytes).map_err(problem)?;
    let mut out = String::with_capacity(32);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

pub(super) fn create(library: &[u8]) -> Result<Box<dyn AgentFiles>, Arc<str>> {
    let tmp_root = fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"));
    crate::backend::cleanup_stale_microscope_dirs(&tmp_root);
    let mut directory = PathBuf::new();
    let mut created = false;
    for _ in 0..8 {
        let dir_name = format!(
            "{}{}",
            microscope_lang_python::SCRIPT_DIRECTORY_PREFIX,
            random_hex_128()?
        );
        let candidate = tmp_root.join(dir_name);
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        match builder.create(&candidate) {
            Ok(()) => {
                directory = candidate;
                created = true;
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(problem(e)),
        }
    }
    if !created {
        return Err("failed to allocate unique private macOS agent directory".into());
    }

    let lib_path = directory.join("hook.dylib");
    let owner_path = directory.join(crate::backend::OWNER_PID_FILE);
    let wake_path = directory.join("wake");
    let write_res = (|| -> std::io::Result<fs::File> {
        let mut owner = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&owner_path)?;
        owner.write_all(std::process::id().to_string().as_bytes())?;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(&lib_path)?;
        f.write_all(library)?;
        crate::backend::mkfifo_0600(&wake_path)?;
        let wake_fd = crate::backend::open_fifo_rdwr_nonblock_nofollow(&wake_path)?;
        Ok(fs::File::from(wake_fd))
    })();
    let wake_fd = match write_res {
        Ok(fd) => fd,
        Err(err) => {
            let _ = fs::remove_dir_all(&directory);
            return Err(problem(err));
        }
    };

    let library = lib_path
        .to_str()
        .ok_or_else(|| Arc::<str>::from("non-UTF-8 macOS agent library path"))?
        .to_owned();

    Ok(Box::new(MacosAgentFiles {
        directory,
        library,
        wake_fd: Some(wake_fd),
        scripts: BTreeMap::new(),
        closed: false,
    }))
}

impl MacosAgentFiles {
    fn cleanup(&mut self) -> Result<(), Arc<str>> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.wake_fd = None;
        match fs::remove_dir_all(&self.directory) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(problem(e)),
        }
    }
}

impl Drop for MacosAgentFiles {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}

impl AgentFiles for MacosAgentFiles {
    fn library(&self) -> Result<&str, Arc<str>> {
        if self.closed {
            return Err("the macOS agent files are closed".into());
        }
        Ok(&self.library)
    }

    fn script(&mut self, generation: u64, source: &str) -> Result<String, Arc<str>> {
        if self.closed {
            return Err("the macOS agent files are closed".into());
        }
        let name = microscope_lang_python::script_name(generation);
        let path = self.directory.join(name);
        fs::write(&path, source).map_err(problem)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(problem)?;
        let text = path
            .to_str()
            .ok_or_else(|| Arc::<str>::from("non-UTF-8 macOS agent script path"))?
            .to_owned();
        self.scripts.insert(generation, path);
        Ok(text)
    }

    fn anchor(&mut self, _thread: ThreadId) -> Result<(), Arc<str>> {
        Ok(())
    }

    fn acknowledge(&mut self, generation: u64) -> Result<(), Arc<str>> {
        if let Some(path) = self.scripts.remove(&generation) {
            let _ = fs::remove_file(path);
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
        let mut file =
            crate::backend::open_nonblock_no_follow(&self.directory.join("init-error.txt")).ok()?;
        let mut buf = [0_u8; 4096];
        let n = file.read(&mut buf).ok()?;
        let text = std::str::from_utf8(buf.get(..n)?).ok()?.trim();
        (!text.is_empty()).then(|| Arc::from(text))
    }

    fn close(&mut self) -> Result<(), Arc<str>> {
        self.cleanup()
    }

    fn close_after_target_exit(&mut self) -> Result<(), Arc<str>> {
        self.cleanup()
    }
}
