//! Mach-O `dyld` module enumeration, `LoadBias` calculation, and lazy
//! `dyld_shared_cache` fallback for [`MacosDebugBackend`].

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use object::{Object as _, ObjectSegment as _};

use crate::debug_info::dyld_cache::SharedCache;
use crate::debug_info::{DebugFileSearch, DebugInfo};
use crate::target::tls::CLibrary;
use crate::target::traits::{AnonymousCode, ModuleMapping, ProcessMappings, ProcessProgram};
use crate::{Error, LoadBias, ModuleImageId, Result, VirtualAddress};

use super::dyld::{DyldSnapshot, read_dyld_snapshot};
use super::sys;
use super::task::MacosTask;

static SYSTEM_SHARED_CACHE: OnceLock<Option<Arc<SharedCache>>> = OnceLock::new();

pub fn system_shared_cache() -> Option<&'static Arc<SharedCache>> {
    SYSTEM_SHARED_CACHE
        .get_or_init(|| SharedCache::open_system().map(Arc::new))
        .as_ref()
}

/// Computes the file's static `__TEXT` segment `vmaddr` (typically `0x1_0000_0000`
/// for arm64 executables, `0` for dylibs).
pub fn static_text_vmaddr(path: &Path) -> Option<u64> {
    let file = fs::File::open(path).ok()?;
    let cache = object::ReadCache::new(file);
    let obj = crate::debug_info::macho::parse_native_read_ref(&cache).ok()?;
    for seg in obj.segments() {
        if seg.name().ok().flatten() == Some("__TEXT") {
            return Some(seg.address());
        }
    }
    obj.segments().next().map(|s| s.address())
}

/// Converts a live [`DyldSnapshot`] into OS-neutral [`ProcessMappings`] for
/// `Controller::refresh_modules`.
pub fn dyld_to_process_mappings(snap: &DyldSnapshot) -> ProcessMappings {
    let mut files = Vec::with_capacity(snap.images.len());
    for img in &snap.images {
        let inode = fs::metadata(&img.path).map_or_else(|_| path_hash(&img.path), |m| m.ino());
        files.push(ModuleMapping {
            path: img.path.clone(),
            inode,
            start: img.load_address,
            file_offset: 0,
            deleted: false,
            executable: true,
        });
    }
    ProcessMappings {
        files,
        headers: Vec::new(),
        vdso: None,
        anonymous_code: Vec::new(),
        file_code: BTreeMap::new(),
    }
}

/// Returns anonymous executable VM regions (e.g. V8 / JSC `MAP_JIT` ranges)
/// that do not overlap any loaded Mach-O image in `dyld_files`.
pub fn anonymous_code_mappings(
    task: &MacosTask,
    dyld_files: &[ModuleMapping],
) -> Vec<AnonymousCode> {
    let Ok(regions) = task.vm_regions() else {
        return Vec::new();
    };
    let dyld_ranges: Vec<(u64, u64)> = dyld_files
        .iter()
        .map(|m| {
            let len = super::sampler::macho_image_span(&m.path).unwrap_or(0x10_0000);
            (m.start, m.start.saturating_add(len))
        })
        .collect();
    let mut out = Vec::new();
    for r in regions {
        if r.size == 0 || (r.protection & super::types::VM_PROT_EXECUTE) == 0 {
            continue;
        }
        let r_end = r.address.saturating_add(r.size);
        if dyld_ranges.iter().any(|&(s, e)| r.address < e && s < r_end) {
            continue;
        }
        out.push(AnonymousCode {
            range: r.address..r_end,
            writable: (r.protection & super::types::VM_PROT_WRITE) != 0,
        });
    }
    out
}

/// Identifies a Mach-O mapping from `dyld_all_image_infos` and computes its
/// signed [`LoadBias`] (`load_address - static_text_vmaddr`).
pub fn identify_macho_module(
    mapping: &ModuleMapping,
    shared_cache_slide: u64,
) -> (PathBuf, LoadBias) {
    let bias = if mapping.path.is_file() {
        let base = static_text_vmaddr(&mapping.path).unwrap_or(0);
        LoadBias::new(mapping.start.wrapping_sub(base))
    } else if shared_cache_slide != 0 {
        LoadBias::new(shared_cache_slide)
    } else {
        LoadBias::default()
    };
    (mapping.path.clone(), bias)
}

/// Loads Mach-O debuginfo for each requested `(path, image_id)` pair, falling
/// back to the system `dyld_shared_cache` for system dylibs not present on disk.
pub fn load_macho_modules(
    modules: &[(PathBuf, ModuleImageId)],
    search: &DebugFileSearch,
) -> Vec<Result<DebugInfo>> {
    modules
        .iter()
        .map(|(path, id)| {
            if path.is_file() {
                return crate::debug_info::load_module(path, *id, search);
            }
            if let Some(cache) = system_shared_cache()
                && let Some(path_str) = path.to_str()
                && let Ok(info) = cache.load_image(path_str, *id)
            {
                return Ok(info);
            }
            Err(Error::internal(format!(
                "Mach-O module {} not found on disk or in system dyld shared cache",
                path.display()
            )))
        })
        .collect()
}

/// Computes the main executable's ASLR slide (`load_address - image_base`) from
/// `dyld_all_image_infos`.
pub fn main_executable_load_bias(
    task: &MacosTask,
    executable: &Path,
    image_base: u64,
) -> Result<LoadBias> {
    let snap = read_dyld_snapshot(task, false)?;
    let canon_exec = fs::canonicalize(executable).ok();
    let found = snap.images.iter().find(|img| {
        img.path == executable
            || canon_exec
                .as_ref()
                .is_some_and(|c| fs::canonicalize(&img.path).ok().as_ref() == Some(c))
    });
    let Some(main_img) = found else {
        return Err(Error::internal(format!(
            "executable {} not present in dyld_all_image_infos",
            executable.display()
        )));
    };
    Ok(LoadBias::new(
        main_img.load_address.wrapping_sub(image_base),
    ))
}

/// Returns `dyld_image_notifier` address for installing the `dlopen`/`dlclose`
/// breakpoint hook.
pub fn dyld_notifier_address(task: &MacosTask) -> Option<VirtualAddress> {
    let snap = read_dyld_snapshot(task, false).ok()?;
    snap.notifier_address.map(VirtualAddress::new)
}

/// Reads the new executable identity after `execve(2)` replaces the image.
pub fn read_process_program(pid: u32) -> Result<ProcessProgram> {
    let path = sys::process_path(pid).ok_or_else(|| {
        Error::internal(format!("failed to resolve executable path for pid {pid}"))
    })?;
    let meta = fs::metadata(&path)
        .map_err(|e| Error::internal(format!("stat {} failed: {e}", path.display())))?;
    Ok(ProcessProgram {
        path,
        identity: crate::backend::FileIdentity { inode: meta.ino() },
        c_library: CLibrary::Darwin,
    })
}

fn path_hash(path: &Path) -> u64 {
    use std::os::unix::ffi::OsStrExt as _;
    let mut h = 0xcbf2_9ce4_8422_2325_u64;
    for &b in path.as_os_str().as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}
