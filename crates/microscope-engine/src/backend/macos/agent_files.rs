//! Private temporary directory manager staging a runtime agent's companion
//! `hook.dylib` and per-generation bootstrap scripts on macOS.
//!
//! Places files in a `0o700` `.microscope-<32hex>` directory inside `/tmp`
//! (matching `microscope_lang_python::is_script_filename`) so the target
//! process can `dlopen` `hook.dylib` and execute `agent-<gen>.py` without
//! touching user directories.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::ThreadId;
use crate::target::traits::AgentFiles;

static DIR_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug)]
struct MacosAgentFiles {
    directory: PathBuf,
    library: String,
    scripts: BTreeMap<u64, PathBuf>,
    closed: bool,
}

fn problem(error: impl std::fmt::Display) -> Arc<str> {
    format!("macOS agent file operation failed: {error}").into()
}

pub(super) fn create(library: &[u8]) -> Result<Box<dyn AgentFiles>, Arc<str>> {
    let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let [lo, hi] = now
        .to_le_bytes()
        .as_chunks::<8>()
        .0
        .try_into()
        .map_or([0_u64, 0_u64], |[a, b]: [[u8; 8]; 2]| {
            [u64::from_le_bytes(a), u64::from_le_bytes(b)]
        });
    let random = format!(
        "{:016x}{:016x}",
        (u64::from(std::process::id()) << 32) ^ seq,
        lo ^ hi
    );
    let dir_name = format!(
        "{}{random}",
        microscope_lang_python::SCRIPT_DIRECTORY_PREFIX
    );
    let tmp_root = fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"));
    let directory = tmp_root.join(dir_name);
    fs::create_dir(&directory).map_err(problem)?;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).map_err(problem)?;

    let lib_path = directory.join("hook.dylib");
    fs::write(&lib_path, library).map_err(problem)?;
    fs::set_permissions(&lib_path, fs::Permissions::from_mode(0o700)).map_err(problem)?;

    let library = lib_path
        .to_str()
        .ok_or_else(|| Arc::<str>::from("non-UTF-8 macOS agent library path"))?
        .to_owned();

    Ok(Box::new(MacosAgentFiles {
        directory,
        library,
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

    fn close(&mut self) -> Result<(), Arc<str>> {
        self.cleanup()
    }

    fn close_after_target_exit(&mut self) -> Result<(), Arc<str>> {
        self.cleanup()
    }
}
