//! Unified `/proc/<pid>/maps` reader and parser (with zombie-leader `/task/*/maps` fallback)
//! and `own_vdso` loader shared across the debugger, profiler, and syscall tracer.

use std::collections::BTreeSet;
use std::ops::Range;
use std::path::{Path, PathBuf};

/// Parsed entry from one line of `/proc/<pid>/maps`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapEntry<'a> {
    pub start: u64,
    pub end: u64,
    pub readable: bool,
    pub writable: bool,
    pub executable: bool,
    pub file_offset: u64,
    pub inode: u64,
    pub path: &'a [u8],
}

impl<'a> MapEntry<'a> {
    #[must_use]
    pub fn path_str(&self) -> Option<&'a str> {
        std::str::from_utf8(self.path).ok()
    }
}

/// Parses one line of `/proc/<pid>/maps` (raw bytes, without trailing `\n`).
///
/// Returns `None` if the line is malformed (missing fields, invalid hex bounds/offset,
/// or non-numeric inode).
#[must_use]
pub fn parse_maps_line(line: &[u8]) -> Option<MapEntry<'_>> {
    let mut fields = line.splitn(6, |byte| *byte == b' ');
    let (Some(range), Some(permissions), Some(offset), Some(_device), Some(inode)) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return None;
    };

    let path = fields.next().unwrap_or_default().trim_ascii_start();
    let hex = |text: &[u8]| u64::from_str_radix(std::str::from_utf8(text).ok()?, 16).ok();
    let mut bounds = range.splitn(2, |byte| *byte == b'-');
    let (Some(start), Some(end), Some(file_offset)) = (
        bounds.next().and_then(hex),
        bounds.next().and_then(hex),
        hex(offset),
    ) else {
        return None;
    };

    let inode = std::str::from_utf8(inode).ok()?.parse().ok()?;
    Some(MapEntry {
        start,
        end,
        readable: permissions.first() == Some(&b'r'),
        writable: permissions.get(1) == Some(&b'w'),
        executable: permissions.get(2) == Some(&b'x'),
        file_offset,
        inode,
        path,
    })
}

/// Iterates over every non-empty line of `/proc/<pid>/maps`, yielding `Ok(MapEntry)`
/// or `Err(raw_line)` on malformed lines so strict callers can report errors while
/// tolerant callers can `.filter_map(Result::ok)`.
pub fn parse_maps_lines(maps: &[u8]) -> impl Iterator<Item = Result<MapEntry<'_>, &[u8]>> {
    maps.split(|&byte| byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .filter(|line| !line.is_empty())
        .map(|line| parse_maps_line(line).ok_or(line))
}

/// Reads `<proc_pid>/maps`, falling back to any thread's `task/*/maps` when the
/// leader's maps file is empty (for instance, after the leader exited as a zombie).
pub fn read_proc_maps_bytes_in(proc_pid: &Path) -> std::io::Result<Vec<u8>> {
    let maps = std::fs::read(proc_pid.join("maps"))?;
    if !maps.is_empty() {
        return Ok(maps);
    }

    let Ok(threads) = std::fs::read_dir(proc_pid.join("task")) else {
        return Ok(maps);
    };

    Ok(threads
        .filter_map(|thread| std::fs::read(thread.ok()?.path().join("maps")).ok())
        .find(|maps| !maps.is_empty())
        .unwrap_or(maps))
}

/// Reads `/proc/<pid>/maps` as raw bytes with zombie-leader `task/*/maps` fallback.
pub fn read_proc_maps_bytes(pid: u32) -> std::io::Result<Vec<u8>> {
    read_proc_maps_bytes_in(Path::new(&format!("/proc/{pid}")))
}

/// Reads `/proc/<pid>/maps` as UTF-8 text with zombie-leader `task/*/maps` fallback.
pub fn read_proc_maps_string(pid: u32) -> std::io::Result<String> {
    let bytes = read_proc_maps_bytes(pid)?;
    String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// Finds the contiguous `[vdso]` virtual-address range inside `/proc/<pid>/maps` text.
#[must_use]
pub fn vdso_mapping(maps: &str) -> Option<Range<u64>> {
    let mut mapping: Option<Range<u64>> = None;
    for entry in parse_maps_lines(maps.as_bytes()).filter_map(Result::ok) {
        if entry.path != b"[vdso]" {
            continue;
        }
        match &mut mapping {
            None => mapping = Some(entry.start..entry.end),
            Some(existing) if existing.end == entry.start => existing.end = entry.end,
            Some(_) => break,
        }
    }
    mapping
}

/// Reads the current process's `[vdso]` image and its ELF link base address.
#[must_use]
pub fn own_vdso() -> Option<(Vec<u8>, u64)> {
    let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
    let range = vdso_mapping(&maps)?;
    let memory = std::fs::File::open("/proc/self/mem").ok()?;
    let image = crate::backend::linux::vdso::read_memory_image(
        range.start,
        range.end,
        |address, buffer| {
            std::os::unix::fs::FileExt::read_exact_at(&memory, buffer, address).is_ok()
        },
    )
    .ok()?;

    let link = image
        .load_bias
        .wrapping_unload(crate::VirtualAddress::new(range.start));
    Some((image.data, link.get()))
}

/// Canonical paths of every non-deleted executable file mapped in `/proc/<pid>/maps`.
#[must_use]
pub fn mapped_executable_paths(pid: u32) -> Vec<PathBuf> {
    let Ok(bytes) = read_proc_maps_bytes(pid) else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    for entry in parse_maps_lines(&bytes).filter_map(Result::ok) {
        if !entry.executable {
            continue;
        }
        let Some(path) = entry.path_str() else {
            continue;
        };
        if path.starts_with('/')
            && !path.ends_with(" (deleted)")
            && let Ok(canonical) = std::fs::canonicalize(path)
        {
            seen.insert(canonical);
        }
    }
    seen.into_iter().collect()
}
