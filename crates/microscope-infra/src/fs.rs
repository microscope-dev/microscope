//! Durable atomic file persistence (`tmp -> write -> sync -> rename -> dir sync`).

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write as _},
    path::Path,
};

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;

/// Atomically writes `bytes` to `path` by creating a sibling temporary file,
/// syncing its contents, renaming it over `path`, and syncing the parent directory.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_inner(path, bytes, None)
}

/// Atomically writes `bytes` to `path` with explicit Unix file permissions
/// (e.g. `0o600` for secrets or spool files).
pub fn write_atomic_mode(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    write_atomic_inner(path, bytes, Some(mode))
}

fn write_atomic_inner(path: &Path, bytes: &[u8], mode: Option<u32>) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned());
    let temp = path.with_file_name(format!(".{file_name}.new"));

    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if let Some(m) = mode {
        opts.mode(m);
    }
    #[cfg(not(unix))]
    let _ = mode;

    let mut file = opts.open(&temp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);

    fs::rename(&temp, path)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_atomic_replaces_existing_file() {
        let dir =
            std::env::temp_dir().join(format!("microscope-infra-fs-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("state.bin");
        write_atomic(&path, b"first").expect("first write");
        assert_eq!(fs::read(&path).expect("read first"), b"first");
        write_atomic_mode(&path, b"second", 0o600).expect("second write");
        assert_eq!(fs::read(&path).expect("read second"), b"second");
        let _ = fs::remove_dir_all(&dir);
    }
}
