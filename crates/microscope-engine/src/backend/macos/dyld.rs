//! Reads `dyld_all_image_infos` from a target macOS process via [`MacosTask`].
//!
//! Computes loaded image addresses, paths, `dyld_image_notifier` hook address,
//! and shared-cache slide, hiding `libmicroscope_preload.dylib` from user
//! module lists by default.

use std::path::{Path, PathBuf};

use crate::{Error, Result};

use super::sys;
use super::task::{MacosTask, PRELOAD_DYLIB_BASENAME};

/// Offsets inside Apple SDK 14.4 `struct dyld_all_image_infos` (arm64).
const OFF_INFO_ARRAY_COUNT: u64 = 4;
const OFF_INFO_ARRAY: u64 = 8;
const OFF_NOTIFICATION: u64 = 16;
const OFF_DYLD_LOAD_ADDRESS: u64 = 32;
const OFF_SHARED_CACHE_SLIDE: u64 = 152;
const OFF_CHANGE_TIMESTAMP: u64 = 184;
const OFF_DYLD_PATH: u64 = 192;
const DYLD_HEADER_BYTES: usize = 200;
const DYLD_IMAGE_INFO_SIZE: usize = 24;
const MAX_DYLD_IMAGES: usize = 8192;

/// Cheap fingerprint of `dyld_all_image_infos` read in one 192-byte VM read (~2 µs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DyldHeaderKey {
    pub all_image_info_addr: u64,
    pub info_array_count: u32,
    pub info_array_ptr: u64,
    pub change_timestamp: u64,
}

/// Reads only the `dyld_all_image_infos` header fingerprint for fast cache validation.
pub fn read_dyld_header_key(task: &MacosTask) -> Result<Option<DyldHeaderKey>> {
    let (all_image_info_addr, _size, _format) = task
        .with_port(sys::task_dyld_info)?
        .map_err(|e| Error::internal(format!("task_info(TASK_DYLD_INFO) failed: {e}")))?;
    if all_image_info_addr == 0 {
        return Ok(None);
    }
    let mut header = [0_u8; DYLD_HEADER_BYTES];
    let read_len = task
        .read_memory(all_image_info_addr, &mut header)
        .map_err(|e| {
            Error::internal(format!(
                "failed to read dyld_all_image_infos at {all_image_info_addr:#x}: {e}"
            ))
        })?;
    let info_array_count = read_u32(&header, OFF_INFO_ARRAY_COUNT).unwrap_or(0);
    let info_array_ptr = read_u64(&header, OFF_INFO_ARRAY).unwrap_or(0);
    let change_timestamp = if read_len >= usize::try_from(OFF_CHANGE_TIMESTAMP).unwrap_or(184) + 8 {
        read_u64(&header, OFF_CHANGE_TIMESTAMP).unwrap_or(0)
    } else {
        0
    };
    Ok(Some(DyldHeaderKey {
        all_image_info_addr,
        info_array_count,
        info_array_ptr,
        change_timestamp,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DyldImage {
    pub load_address: u64,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct DyldSnapshot {
    pub images: Vec<DyldImage>,
    pub notifier_address: Option<u64>,
    pub shared_cache_slide: u64,
}

/// Enumerates loaded Mach-O images via `TASK_DYLD_INFO`.
///
/// Filters out Microscope's injected `libmicroscope_preload.dylib` unless
/// `include_preload` is `true`.
pub fn read_dyld_snapshot(task: &MacosTask, include_preload: bool) -> Result<DyldSnapshot> {
    let (all_image_info_addr, _size, _format) = task
        .with_port(sys::task_dyld_info)?
        .map_err(|e| Error::internal(format!("task_info(TASK_DYLD_INFO) failed: {e}")))?;

    if all_image_info_addr == 0 {
        return Ok(DyldSnapshot {
            images: Vec::new(),
            notifier_address: None,
            shared_cache_slide: 0,
        });
    }

    let mut header = [0_u8; DYLD_HEADER_BYTES];
    let read_len = task
        .read_memory(all_image_info_addr, &mut header)
        .map_err(|e| {
            Error::internal(format!(
                "failed to read dyld_all_image_infos at {all_image_info_addr:#x}: {e}"
            ))
        })?;

    let count = read_u32(&header, OFF_INFO_ARRAY_COUNT).unwrap_or(0);
    let array_ptr = read_u64(&header, OFF_INFO_ARRAY).unwrap_or(0);
    let notifier = read_u64(&header, OFF_NOTIFICATION).filter(|&a| a != 0);
    let cache_slide = if read_len >= usize::try_from(OFF_SHARED_CACHE_SLIDE).unwrap_or(152) + 8 {
        read_u64(&header, OFF_SHARED_CACHE_SLIDE).unwrap_or(0)
    } else {
        0
    };

    let n = usize::try_from(count).unwrap_or(0).min(MAX_DYLD_IMAGES);
    let mut images = Vec::with_capacity(n);
    if n > 0 && array_ptr != 0 {
        let mut raw = vec![0_u8; n * DYLD_IMAGE_INFO_SIZE];
        if task.read_memory_exact(array_ptr, &mut raw).is_ok() {
            for entry in raw.as_chunks::<DYLD_IMAGE_INFO_SIZE>().0 {
                let load_address = read_u64(entry, 0).unwrap_or(0);
                let path_ptr = read_u64(entry, 8).unwrap_or(0);
                if load_address == 0 || path_ptr == 0 {
                    continue;
                }
                let Some(path) = read_c_path(task, path_ptr) else {
                    continue;
                };
                if !include_preload && is_preload_dylib(&path, task.preload_dylib_path()) {
                    continue;
                }
                images.push(DyldImage { load_address, path });
            }
        }
    }

    // dyld does not list itself in `infoArray`, and its `start` is the
    // outermost frame of every main thread.
    if let Some(load_address) = read_u64(&header, OFF_DYLD_LOAD_ADDRESS).filter(|&a| a != 0)
        && !images.iter().any(|img| img.load_address == load_address)
    {
        let dyld_path = (read_len >= DYLD_HEADER_BYTES)
            .then(|| read_u64(&header, OFF_DYLD_PATH).filter(|&a| a != 0))
            .flatten()
            .and_then(|addr| read_c_path(task, addr))
            .unwrap_or_else(|| PathBuf::from("/usr/lib/dyld"));
        images.push(DyldImage {
            load_address,
            path: dyld_path,
        });
    }

    Ok(DyldSnapshot {
        images,
        notifier_address: notifier,
        shared_cache_slide: cache_slide,
    })
}

fn is_preload_dylib(path: &Path, staged: Option<&Path>) -> bool {
    if let Some(staged) = staged
        && path == staged
    {
        return true;
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.ends_with(PRELOAD_DYLIB_BASENAME))
}

fn read_c_path(task: &MacosTask, addr: u64) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;
    let mut buf = [0_u8; 1024];
    let n = task.read_memory(addr, &mut buf).ok()?;
    let slice = buf.get(..n)?;
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    if end == 0 {
        return None;
    }
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(
        slice.get(..end)?,
    )))
}

fn read_u32(bytes: &[u8], offset: u64) -> Option<u32> {
    let off = usize::try_from(offset).ok()?;
    Some(u32::from_le_bytes(
        bytes.get(off..off + 4)?.try_into().ok()?,
    ))
}

fn read_u64(bytes: &[u8], offset: u64) -> Option<u64> {
    let off = usize::try_from(offset).ok()?;
    Some(u64::from_le_bytes(
        bytes.get(off..off + 8)?.try_into().ok()?,
    ))
}
