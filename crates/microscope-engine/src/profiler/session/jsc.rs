//! Command classification and temporary jitdump directory management for
//! `JavaScriptCore` and Bun executables (including wrappers and `#!` scripts).

use std::path::{Path, PathBuf};
use std::process::Command;

use super::which;

pub(super) struct JitDumpDir {
    pub(super) path: PathBuf,
}

impl JitDumpDir {
    pub(super) fn create() -> Option<Self> {
        use std::os::unix::fs::DirBuilderExt as _;

        let base = std::env::temp_dir();
        for _ in 0..8 {
            let mut raw = [0_u8; 16];
            getrandom::fill(&mut raw).ok()?;
            let path = base.join(format!(
                "microscope-jitdump-{:032x}",
                u128::from_le_bytes(raw)
            ));
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Some(Self { path }),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => return None,
            }
        }
        None
    }
}

impl Drop for JitDumpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn is_jsc_program_name(program: &std::ffi::OsStr) -> bool {
    let Some(name) = Path::new(program).file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower == "jsc" || lower.starts_with("jsc-")
}

fn is_wrapper_command(program: &std::ffi::OsStr) -> bool {
    let Some(wrapper) = Path::new(program).file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    matches!(
        wrapper,
        "taskset" | "env" | "nice" | "ionice" | "numactl" | "timeout" | "stdbuf" | "chrt"
    )
}

pub(super) fn shebang_interpreter(path: &Path) -> Option<std::ffi::OsString> {
    use std::io::Read as _;

    let mut file = std::fs::File::open(path).ok()?;
    let mut head = [0_u8; 256];
    let n = file.read(&mut head).ok()?;
    let line = head.get(..n)?.strip_prefix(b"#!")?;
    let end = line
        .iter()
        .position(|&b| b == b'\n' || b == b'\r')
        .unwrap_or(line.len());
    let text = std::str::from_utf8(line.get(..end)?).ok()?.trim();
    let mut parts = text.split_ascii_whitespace();
    let first = parts.next()?;
    let base = Path::new(first).file_name().and_then(|s| s.to_str())?;
    if base == "env" {
        for token in parts {
            if token == "--" {
                continue;
            }
            if token.starts_with('-') || token.contains('=') {
                continue;
            }
            return Some(std::ffi::OsString::from(token));
        }
        return None;
    }
    Some(std::ffi::OsString::from(first))
}

fn is_jsc_target(program: &std::ffi::OsStr, depth: u8) -> bool {
    if is_jsc_program_name(program) {
        return true;
    }
    if depth >= 3 {
        return false;
    }
    let Some(resolved) = which(Path::new(program)) else {
        return false;
    };
    if let Some(interp) = shebang_interpreter(&resolved) {
        return is_jsc_target(&interp, depth + 1);
    }
    crate::debug_info::elf::is_bun_file(&resolved)
}

pub(super) fn is_bun_target(program: &std::ffi::OsStr, depth: u8) -> bool {
    if depth >= 3 {
        return false;
    }
    let Some(resolved) = which(Path::new(program)) else {
        return false;
    };
    if let Some(interp) = shebang_interpreter(&resolved) {
        return is_bun_target(&interp, depth + 1);
    }
    crate::debug_info::elf::is_bun_file(&resolved)
}

pub(super) fn is_jsc_command(command: &Command) -> bool {
    if is_jsc_target(command.get_program(), 0) {
        return true;
    }
    if !is_wrapper_command(command.get_program()) {
        return false;
    }
    command.get_args().any(|arg| is_jsc_target(arg, 0))
}

pub(super) fn is_bun_command(command: &Command) -> bool {
    if is_bun_target(command.get_program(), 0) {
        return true;
    }
    if !is_wrapper_command(command.get_program()) {
        return false;
    }
    command.get_args().any(|arg| is_bun_target(arg, 0))
}

pub(super) fn command_or_env_has(command: &Command, key: &str) -> bool {
    let key_os = std::ffi::OsStr::new(key);
    for (k, v) in command.get_envs() {
        if k == key_os {
            return v.is_some();
        }
    }
    std::env::var_os(key_os).is_some()
}
