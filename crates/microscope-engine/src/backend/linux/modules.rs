//! Linux `/proc/<pid>/maps` reader and parser.

use std::collections::BTreeMap;
use std::fs;
use std::ops::Range;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use nix::unistd::Pid;
use object::{Object as _, ObjectSegment as _};

use crate::backend::FileIdentity;
use crate::control::{TargetError, backend_error};
pub use crate::target::traits::{AnonymousCode, ModuleMapping, ProcessMappings};
use crate::{Error, LoadBias, Result};

pub fn identify_mapped_module(mapping: &ModuleMapping) -> Option<(PathBuf, LoadBias)> {
    if mapping.deleted {
        return None;
    }

    let path = if mapping.path.starts_with("/proc") {
        mapping.path.clone()
    } else {
        fs::canonicalize(&mapping.path).ok()?
    };

    if fs::metadata(&path).ok()?.ino() != mapping.inode {
        return None;
    }

    let bias = mapped_module_load_bias(mapping).ok()?;
    Some((path, bias))
}

pub fn mapped_module_load_bias(mapping: &ModuleMapping) -> Result<LoadBias> {
    let page_size = crate::backend::page_size() as u64;
    debug_assert!(page_size.is_power_of_two(), "a page is {page_size} bytes");
    let page_mask = !(page_size - 1);
    let file = object::ReadCache::new(fs::File::open(&mapping.path)?);
    if let Some(result) = crate::debug_info::elf::elf_load_bias(
        &file,
        mapping.start,
        mapping.file_offset,
        mapping.executable,
        page_mask,
    ) {
        return result
            .map(LoadBias::new)
            .map_err(|()| backend_error(TargetError::LoadBias(mapping.path.clone())));
    }
    let object =
        object::File::parse(&file).map_err(|error| Error::backend(TargetError::Object(error)))?;

    for segment in object.segments() {
        let (file_offset, _) = segment.file_range();
        if file_offset & page_mask != mapping.file_offset {
            continue;
        }

        let executable = matches!(
            segment.flags(),
            object::SegmentFlags::Elf { p_flags } if p_flags & object::elf::PF_X != 0
        );
        if executable != mapping.executable {
            continue;
        }

        let image_start = segment.address() & page_mask;

        return mapping
            .start
            .checked_sub(image_start)
            .map(LoadBias::new)
            .ok_or_else(|| backend_error(TargetError::LoadBias(mapping.path.clone())));
    }

    Err(backend_error(TargetError::LoadBias(mapping.path.clone())))
}

pub fn load_bias(
    pid: Pid,
    executable: &Path,
    image_base: u64,
    identity: FileIdentity,
) -> Result<LoadBias> {
    load_bias_in(&read_maps(pid)?, executable, image_base, identity)
}

pub fn load_bias_in(
    maps: &str,
    executable: &Path,
    image_base: u64,
    identity: FileIdentity,
) -> Result<LoadBias> {
    parse_maps(maps)?
        .into_iter()
        .find(|mapping| mapping.inode == identity.inode && mapping.file_offset == 0)
        .and_then(|mapping| mapping.start.checked_sub(image_base))
        .map(LoadBias::new)
        .ok_or_else(|| backend_error(TargetError::LoadBias(executable.to_owned())))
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

/// Reads `/proc/<pid>/maps`, falling back to any thread's `task/*/maps` when the
/// leader's maps file is empty (for instance, after the leader exited as a zombie).
pub fn read_maps(pid: Pid) -> std::io::Result<String> {
    let raw = u32::try_from(pid.as_raw())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid pid"))?;
    read_proc_maps_string(raw)
}

pub fn module_mappings(pid: Pid) -> Result<Vec<ModuleMapping>> {
    let mut mappings = parse_maps(&read_maps(pid)?)?;
    mappings.retain(|mapping| mapping.executable);
    Ok(mappings)
}

pub fn process_mappings_in(maps: &str) -> Result<ProcessMappings> {
    let parsed = parse_maps(maps)?;
    let (files, headers): (Vec<_>, Vec<_>) =
        parsed.into_iter().partition(|mapping| mapping.executable);
    let headers = headers
        .into_iter()
        .filter(|mapping| mapping.file_offset == 0)
        .collect();
    let mut file_code = BTreeMap::<u64, Vec<Range<u64>>>::new();
    for entry in crate::process_atlas::maps::parse_maps_lines(maps.as_bytes())
        .filter_map(std::result::Result::ok)
    {
        if entry.inode != 0 && entry.executable {
            file_code
                .entry(entry.inode)
                .or_default()
                .push(entry.start..entry.end);
        }
    }
    Ok(ProcessMappings {
        files,
        headers,
        vdso: crate::process_atlas::maps::vdso_mapping(maps),
        anonymous_code: anonymous_code(maps),
        file_code,
    })
}

fn anonymous_code(maps: &str) -> Vec<AnonymousCode> {
    crate::process_atlas::maps::parse_maps_lines(maps.as_bytes())
        .filter_map(std::result::Result::ok)
        .filter(|entry| {
            entry.inode == 0
                && entry.executable
                && (entry.path.is_empty() || entry.path.starts_with(b"[anon:"))
        })
        .map(|entry| AnonymousCode {
            range: entry.start..entry.end,
            writable: entry.writable,
        })
        .collect()
}

pub fn parse_maps(maps: &str) -> Result<Vec<ModuleMapping>> {
    let mut mappings = Vec::new();

    for parsed in crate::process_atlas::maps::parse_maps_lines(maps.as_bytes()) {
        let entry = parsed.map_err(|raw| {
            backend_error(TargetError::InvalidMapping(
                String::from_utf8_lossy(raw).into_owned(),
            ))
        })?;
        let Ok(path) = std::str::from_utf8(entry.path) else {
            continue;
        };
        if entry.inode == 0 || !path.starts_with('/') {
            continue;
        }
        let (path, deleted) = path
            .strip_suffix(" (deleted)")
            .map_or((path, false), |path| (path, true));
        mappings.push(ModuleMapping {
            path: PathBuf::from(path),
            inode: entry.inode,
            start: entry.start,
            file_offset: entry.file_offset,
            deleted,
            executable: entry.executable,
        });
    }

    mappings.sort();
    mappings.dedup();
    Ok(mappings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_parser_preserves_distinct_loads_and_rejects_corruption() {
        let maps = concat!(
            "1000-2000 r--p 00000000 00:01 7 /opt/lib/libsame.so\n",
            "2000-3000 r-xp 00001000 00:01 7 /opt/lib/libsame.so\n",
            "5000-6000 r-xp 00001000 00:01 7 /opt/lib/libsame.so\n",
            "7000-8000 r-xp 00000000 00:01 8 /opt/bin/app (deleted)\n",
            "9000-a000 r-xp 00000000 00:01 9     /opt/my libs/libspace.so\n",
            "8000-9000 r-xp 00000000 00:00 0 [vdso]\n",
            "b000-c000 rw-p 00000000 00:00 0\n",
        );
        let mapping = |path: &str, inode, start, file_offset, deleted, executable| ModuleMapping {
            path: PathBuf::from(path),
            inode,
            start,
            file_offset,
            deleted,
            executable,
        };

        assert_eq!(
            parse_maps(maps).expect("valid maps"),
            vec![
                mapping("/opt/bin/app", 8, 0x7000, 0, true, true),
                mapping("/opt/lib/libsame.so", 7, 0x1000, 0, false, false),
                mapping("/opt/lib/libsame.so", 7, 0x2000, 0x1000, false, true),
                mapping("/opt/lib/libsame.so", 7, 0x5000, 0x1000, false, true),
                mapping("/opt/my libs/libspace.so", 9, 0x9000, 0, false, true),
            ]
        );
        assert!(parse_maps("not-a-mapping").is_err());
    }
}
