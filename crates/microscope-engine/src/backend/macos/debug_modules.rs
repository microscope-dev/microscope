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

/// Whether dyld loads the library at `path` from its shared cache.
///
/// It does so even where a file is on disk too, as for `libsystem_kernel`. That file is
/// laid out differently, and can hold another build of the library.
#[must_use]
pub fn in_system_cache(path: &Path) -> bool {
    cached_text_vmaddr(path).is_some()
}

fn cached_text_vmaddr(path: &Path) -> Option<u64> {
    system_shared_cache()?.image_text_address(path.to_str()?)
}

/// The static `vmaddr` of an image's `__TEXT` segment (typically `0x1_0000_0000` for
/// arm64 executables, and `0` for dylibs outside the shared cache).
pub fn static_text_vmaddr(path: &Path) -> Option<u64> {
    if let Some(address) = cached_text_vmaddr(path) {
        return Some(address);
    }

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
    let bias = static_text_vmaddr(&mapping.path)
        .map_or(shared_cache_slide, |base| mapping.start.wrapping_sub(base));
    let bias = LoadBias::new(bias);
    (mapping.path.clone(), bias)
}

/// Loads Mach-O debuginfo for each requested `(path, image_id)` pair, from the system
/// `dyld_shared_cache` for the libraries it holds.
pub fn load_macho_modules(
    modules: &[(PathBuf, ModuleImageId)],
    search: &DebugFileSearch,
) -> Vec<Result<DebugInfo>> {
    modules
        .iter()
        .map(|(path, id)| {
            if let Some(info) = super::host::load_system_cached_module(path, *id) {
                return Ok(info);
            }
            if path.is_file() {
                return crate::debug_info::load_module(path, *id, search);
            }
            Err(Error::internal(format!(
                "Mach-O module {} not found on disk or in system dyld shared cache",
                path.display()
            )))
        })
        .collect()
}

/// Computes the main executable's ASLR slide (`load_address - image_base`) from
/// `dyld_all_image_infos`, falling back to scanning executable VM regions for
/// the sole `MH_EXECUTE` Mach-O header when attaching during early `_dyld_start`
/// before `dyld` has populated `infoArray`.
pub fn main_executable_load_bias(
    task: &MacosTask,
    executable: &Path,
    image_base: u64,
) -> Result<LoadBias> {
    let snap = read_dyld_snapshot(task, false)?;
    let canon_exec = fs::canonicalize(executable).ok();
    if let Some(main_img) = snap.images.iter().find(|img| {
        img.path == executable
            || canon_exec
                .as_ref()
                .is_some_and(|c| fs::canonicalize(&img.path).ok().as_ref() == Some(c))
    }) {
        return Ok(LoadBias::new(
            main_img.load_address.wrapping_sub(image_base),
        ));
    }

    if let Some(load_addr) = find_mh_execute_in_vm(task) {
        return Ok(LoadBias::new(load_addr.wrapping_sub(image_base)));
    }

    Err(Error::internal(format!(
        "executable {} not present in dyld_all_image_infos",
        executable.display()
    )))
}

fn find_mh_execute_in_vm(task: &MacosTask) -> Option<u64> {
    const MH_MAGIC_64: u32 = 0xfeed_facf;
    const MH_EXECUTE: u32 = 2;

    let regions = task.vm_regions().ok()?;
    let mut hdr = [0_u8; 16];
    for r in regions {
        if r.size < 16 || (r.protection & super::types::VM_PROT_EXECUTE) == 0 {
            continue;
        }
        if task.read_memory_exact(r.address, &mut hdr).is_ok() {
            let magic = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
            let filetype = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
            if magic == MH_MAGIC_64 && filetype == MH_EXECUTE {
                return Some(r.address);
            }
        }
    }
    None
}

/// Returns `dyld_image_notifier` address for installing the `dlopen`/`dlclose`
/// breakpoint hook once `dyld` has relocated `notification` into mapped executable code.
pub fn dyld_notifier_address(task: &MacosTask) -> Option<VirtualAddress> {
    let snap = read_dyld_snapshot(task, false).ok()?;
    snap.notifier_address
        .filter(|&addr| task.is_executable(addr).unwrap_or(false))
        .map(VirtualAddress::new)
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
