#[cfg(target_os = "linux")]
pub mod bpf_verified;
pub mod chunk_bench;
pub use microscope_debuginfo::dump;
pub mod node_load;
#[cfg(target_os = "linux")]
pub mod overhead;
pub mod snapshot_pause;
#[cfg(target_os = "linux")]
pub mod syscall_overhead;
#[cfg(target_os = "linux")]
pub mod unwind_oracle;

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rayon::prelude::*;

use serde::{Deserialize, Serialize};

use microscope_infra::timings::{Options, Recording, Report};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Measured {
    pub outcome: Result<(), String>,

    pub report: Report,

    pub retained_heap_bytes: Option<i64>,

    #[serde(default)]
    pub retained_parts: Vec<(String, i64)>,

    #[serde(default)]
    pub unkept_in_cache: Option<String>,
}

pub fn measure_load(path: &Path, instructions: bool) -> anyhow::Result<Measured> {
    let recording = Recording::start(Options { instructions })?;
    let before = microscope_infra::timings::alloc::totals();
    let loaded = microscope_debuginfo::debug_info::load_module(
        path,
        microscope_core::ModuleImageId::new(0),
        &microscope_engine::runtime_extensions::with_default_extensions(
            microscope_debuginfo::debug_info::DebugFileSearch::new(
                &microscope_engine::protocol::DebugFileOptions::default(),
            ),
        ),
    );
    let retained = microscope_infra::timings::alloc::totals()
        .since(&before)
        .live_bytes;
    let report = recording.finish()?;
    let counted = report.summary.allocations.is_some();
    let mut retained_parts = Vec::new();
    let mut unkept_in_cache = None;
    let outcome = loaded.map(|loaded| {
        unkept_in_cache = loaded.image.unkept_in_cache().map(ToString::to_string);
        let live = || microscope_infra::timings::alloc::totals().live_bytes;
        let mut freed = |name: &str, part: Box<dyn FnOnce() + '_>| {
            let held = live();
            part();
            retained_parts.push((name.to_owned(), held - live()));
        };

        let microscope_debuginfo::debug_info::DebugInfo {
            image,
            unwind,
            variables,
        } = loaded;
        freed("variables", Box::new(move || drop(variables)));
        freed("unwind", Box::new(move || drop(unwind)));
        freed("image", Box::new(move || drop(image)));
    });

    Ok(Measured {
        outcome: outcome.map_err(|error| error.to_string()),
        report,
        retained_heap_bytes: counted.then_some(retained),
        retained_parts: if counted { retained_parts } else { Vec::new() },
        unkept_in_cache,
    })
}

#[derive(Debug, Default)]
pub struct Warmed {
    pub loaded: usize,

    pub failed: Vec<(PathBuf, String)>,

    pub unkept: Vec<(PathBuf, String)>,
}

pub fn warm(paths: &[PathBuf]) -> anyhow::Result<Warmed> {
    let mut modules = Vec::new();
    for path in paths {
        collect_modules(path, &mut modules)?;
    }

    modules.sort();
    let search = microscope_engine::runtime_extensions::with_default_extensions(
        microscope_debuginfo::debug_info::DebugFileSearch::new(
            &microscope_core::DebugFileOptions::default(),
        ),
    );
    let loads = microscope_infra::pool::install(|| {
        modules
            .par_iter()
            .map(|path| {
                microscope_debuginfo::debug_info::load_module(
                    path,
                    microscope_core::ModuleImageId::new(0),
                    &search,
                )
                .map(|info| {
                    info.image
                        .unkept_in_cache()
                        .map(|why| (path.clone(), why.to_string()))
                })
                .map_err(|error| (path.clone(), error.to_string()))
            })
            .collect::<Vec<_>>()
    })?;

    let mut warmed = Warmed::default();
    for load in loads {
        match load {
            Ok(None) => warmed.loaded += 1,
            Ok(Some(unkept)) => warmed.unkept.push(unkept),
            Err(failure) => warmed.failed.push(failure),
        }
    }

    Ok(warmed)
}

pub fn cache_cutoff(cache_dir: &Path) -> std::io::Result<SystemTime> {
    std::fs::create_dir_all(cache_dir)?;
    let sentinel = cache_dir.join(format!(".warm-cutoff.{}", std::process::id()));
    let _ = std::fs::remove_file(&sentinel);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&sentinel)?;
    let cutoff = file.metadata().and_then(|metadata| metadata.modified());
    drop(file);
    let _ = std::fs::remove_file(&sentinel);
    cutoff
}

pub fn prune_stale_cache_entries(cache_dir: &Path, cutoff: SystemTime) -> std::io::Result<usize> {
    let mut pruned = 0;
    for entry in std::fs::read_dir(cache_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path
            .extension()
            .is_some_and(|ext| ext == "msimg" || ext == "mssym")
        {
            continue;
        }

        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if !metadata.is_file() {
            continue;
        }

        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if modified < cutoff {
            match std::fs::remove_file(&path) {
                Ok(()) => pruned += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }

    Ok(pruned)
}

fn is_warmable_object_header(header: &[u8; 18]) -> bool {
    // ELF executable (`ET_EXEC = 2`) or shared object / PIE (`ET_DYN = 3`).
    if header.starts_with(b"\x7fELF") && matches!(header[16..18], [2 | 3, 0]) {
        return true;
    }
    // 64-bit little-endian Mach-O (`MH_MAGIC_64 = 0xfeed_facf`):
    // `MH_EXECUTE = 2`, `MH_DYLIB = 6`, `MH_BUNDLE = 8`.
    if header[0..4] == [0xcf, 0xfa, 0xed, 0xfe] {
        let filetype = u32::from_le_bytes([header[12], header[13], header[14], header[15]]);
        return matches!(filetype, 2 | 6 | 8);
    }
    // Universal2 Fat Mach-O (`FAT_MAGIC = 0xcafe_babe`, `FAT_MAGIC_64 = 0xcafe_babf`),
    // guarding against Java `.class` files (`0xcafe_babe` with `nfat_arch >= 32`).
    if matches!(header[0..4], [0xca, 0xfe, 0xba, 0xbe | 0xbf]) {
        let nfat = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
        return (1..=16).contains(&nfat);
    }
    false
}

fn collect_modules(path: &Path, modules: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        // Companion `.dSYM` bundles are discovered automatically beside their
        // Mach-O binary; do not walk into `.dSYM` directories as standalone targets.
        if path.extension().is_some_and(|ext| ext == "dSYM") {
            return Ok(());
        }
        for entry in std::fs::read_dir(path)? {
            collect_modules(&entry?.path(), modules)?;
        }

        return Ok(());
    }

    if !metadata.is_file() {
        return Ok(());
    }

    let mut header = [0_u8; 18];
    let read = std::io::Read::read_exact(&mut std::fs::File::open(path)?, &mut header);

    if read.is_ok() && is_warmable_object_header(&header) {
        modules.push(path.to_owned());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warmable_header_recognizes_elf_and_macho_executables_and_skips_java_and_dsym() {
        let mut elf_exec = [0_u8; 18];
        elf_exec[0..4].copy_from_slice(b"\x7fELF");
        elf_exec[16] = 2;
        assert!(is_warmable_object_header(&elf_exec));

        let mut macho_exec = [0_u8; 18];
        macho_exec[0..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
        macho_exec[12] = 2; // MH_EXECUTE
        assert!(is_warmable_object_header(&macho_exec));

        macho_exec[12] = 6; // MH_DYLIB
        assert!(is_warmable_object_header(&macho_exec));

        macho_exec[12] = 10; // MH_DSYM
        assert!(!is_warmable_object_header(&macho_exec));

        let mut fat_macho = [0_u8; 18];
        fat_macho[0..8].copy_from_slice(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 2]);
        assert!(is_warmable_object_header(&fat_macho));

        let mut java_class = [0_u8; 18];
        java_class[0..8].copy_from_slice(&[0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 65]);
        assert!(!is_warmable_object_header(&java_class));
    }
}
