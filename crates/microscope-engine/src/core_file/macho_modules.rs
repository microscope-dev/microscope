//! Mach-O core module UUID extraction, image verification, read-only backing
//! construction, and `DyldCache` fallback loading.

use std::cell::OnceCell;
use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::Arc;

use object::macho;
use object::read::macho::{MachHeader as _, Segment as _};
use object::{LittleEndian, ReadRef};

use crate::control::{TargetError, backend_error};
use crate::debug_info::dyld_cache::SharedCache;
use crate::debug_info::macho::{SliceRef, extract_macho_slice_range};
use crate::protocol::{CoreDumpOptions, CoreModuleState, ModuleIdentity};
use crate::{
    Error, ImageAddress, LoadBias, LoadedModule, ModuleId, ModuleImageId, Result as EngineResult,
    VirtualAddress,
};

use super::elf::{
    CoreDump, CoreError, CoreFileMapping, CoreMemoryError, FileBacking, ImageMappings,
};
use super::files::{ModuleFile, ModuleLocator, hex, open_explicit};
use super::macho::{MachoCoreImage, VM_PROT_WRITE, trim_cstr, u64_at};
use super::post_mortem::{
    ImageFile, LibraryImage, MemoryModule, PlacedFile, Rejected, Rejection, ResolvedModules,
    candidates, choose_unproven, core_module, loaded_state,
};

const CONTENT_COMPARE_CHUNK: u64 = 64 * 1024;
const MAX_FRAME_CHAIN_DEPTH: usize = 128;

const ESSENTIAL_SHARED_CACHE_DYLIBS: [&str; 6] = [
    "/usr/lib/system/libsystem_platform.dylib",
    "/usr/lib/system/libsystem_kernel.dylib",
    "/usr/lib/system/libsystem_c.dylib",
    "/usr/lib/system/libsystem_pthread.dylib",
    "/usr/lib/system/libdyld.dylib",
    "/usr/lib/system/libsystem_malloc.dylib",
];

pub(crate) fn macho_uuid(data: &[u8]) -> Option<[u8; 16]> {
    macho_uuid_from_reader(data, data.len() as u64)
}

pub(crate) fn macho_uuid_from_reader<'data, R: ReadRef<'data>>(
    data: R,
    len: u64,
) -> Option<[u8; 16]> {
    let (offset, size) = extract_macho_slice_range(data, len).ok()?;
    let slice = SliceRef::new(data, offset, size);
    let header = macho::MachHeader64::<LittleEndian>::parse(slice, 0).ok()?;
    let endian = header.endian().ok()?;
    let mut commands = header.load_commands(endian, slice, 0).ok()?;
    while let Ok(Some(cmd)) = commands.next() {
        if cmd.cmd() == macho::LC_UUID
            && let Ok(Some(uuid)) = cmd.uuid()
        {
            return Some(uuid.uuid);
        }
    }
    None
}

pub(super) fn macho_filetype(data: &[u8]) -> Option<u32> {
    let (offset, size) = extract_macho_slice_range(data, data.len() as u64).ok()?;
    let slice = SliceRef::new(data, offset, size);
    let header = macho::MachHeader64::<LittleEndian>::parse(slice, 0).ok()?;
    let endian = header.endian().ok()?;
    Some(header.filetype(endian))
}

pub(super) fn recorded_macho_uuid(
    core: &CoreDump,
    image: &MachoCoreImage,
) -> Result<Option<[u8; 16]>, CoreError> {
    if let Some(uuid) = image.uuid {
        return Ok(Some(uuid));
    }
    let mut buf = vec![0_u8; 4096];
    match core.read_saved(image.load_address, &mut buf) {
        Ok(()) => Ok(macho_uuid(&buf)),
        Err(CoreMemoryError::Unavailable) => Ok(None),
        Err(CoreMemoryError::Io(error)) => Err(error.into()),
    }
}

pub(super) enum MachoEvidence {
    BuildId,
    SavedContent { compared: u64 },
    Mismatch(String),
    Unverifiable,
}

pub(super) enum MachoVerification {
    Placed {
        image: ImageMappings,
        load_bias: LoadBias,
        evidence: MachoEvidence,
        read_only: Vec<Range<u64>>,
    },
    Unplaced(String),
}

struct MachoSegmentLayout {
    name: String,
    vmaddr: u64,
    fileoff: u64,
    filesize: u64,
    writable: bool,
}

struct ParsedMachoFile {
    slice_offset: u64,
    uuid: Option<[u8; 16]>,
    segments: Vec<MachoSegmentLayout>,
}

fn parse_macho_file_layout(file: &[u8]) -> Result<ParsedMachoFile, String> {
    let (slice_offset, slice_size) = extract_macho_slice_range(file, file.len() as u64)
        .map_err(|error| format!("the file is not a 64-bit arm64 Mach-O image: {error}"))?;
    let macho_slice = SliceRef::new(file, slice_offset, slice_size);
    let header = macho::MachHeader64::<LittleEndian>::parse(macho_slice, 0)
        .map_err(|error| format!("the file is not a 64-bit Mach-O image: {error}"))?;
    let endian = header
        .endian()
        .map_err(|_| "the Mach-O file is not little-endian".to_owned())?;
    if header.cputype(endian) != macho::CPU_TYPE_ARM64 {
        return Err("the Mach-O file is not an arm64 image".to_owned());
    }

    let mut uuid = None;
    let mut segments = Vec::new();
    let mut commands = header
        .load_commands(endian, macho_slice, 0)
        .map_err(|_| "the Mach-O file load commands are malformed".to_owned())?;
    while let Ok(Some(cmd)) = commands.next() {
        match cmd.cmd() {
            macho::LC_UUID => {
                if let Ok(Some(cmd_uuid)) = cmd.uuid() {
                    uuid = Some(cmd_uuid.uuid);
                }
            }
            macho::LC_SEGMENT_64 => {
                if let Ok(Some((seg, _))) = cmd.segment_64() {
                    let name = String::from_utf8_lossy(trim_cstr(&seg.segname)).into_owned();
                    let vmsize = seg.vmsize(endian);
                    if name == "__PAGEZERO" || vmsize == 0 {
                        continue;
                    }
                    segments.push(MachoSegmentLayout {
                        name,
                        vmaddr: seg.vmaddr(endian),
                        fileoff: seg.fileoff(endian),
                        filesize: seg.filesize(endian),
                        writable: (seg.initprot.get(endian) & VM_PROT_WRITE) != 0,
                    });
                }
            }
            _ => {}
        }
    }

    Ok(ParsedMachoFile {
        slice_offset,
        uuid,
        segments,
    })
}

pub(super) fn verify_macho_file(
    core: &CoreDump,
    recorded: &MachoCoreImage,
    file: &[u8],
) -> Result<MachoVerification, CoreError> {
    let parsed = match parse_macho_file_layout(file) {
        Ok(parsed) => parsed,
        Err(detail) => return Ok(MachoVerification::Unplaced(detail)),
    };

    let Some(text_seg) = parsed
        .segments
        .iter()
        .find(|seg| seg.name == "__TEXT")
        .or_else(|| parsed.segments.first())
    else {
        return Ok(MachoVerification::Unplaced(
            "the Mach-O file has no loadable segments".to_owned(),
        ));
    };

    let Some(slide) = recorded.load_address.checked_sub(text_seg.vmaddr) else {
        return Ok(MachoVerification::Unplaced(format!(
            "the Mach-O __TEXT address {:#x} exceeds the dumped load address {:#x}",
            text_seg.vmaddr, recorded.load_address
        )));
    };
    let load_bias = LoadBias::new(slide);

    let mut mappings = Vec::new();
    let mut read_only = Vec::new();
    for seg in &parsed.segments {
        if seg.filesize == 0 {
            continue;
        }
        let Some(start) = recorded
            .segments
            .iter()
            .find(|(name, _)| name == &seg.name)
            .map(|(_, addr)| *addr)
            .or_else(|| {
                load_bias
                    .load(ImageAddress::new(seg.vmaddr))
                    .map(VirtualAddress::get)
            })
        else {
            continue;
        };
        let Some(end) = start.checked_add(seg.filesize) else {
            continue;
        };
        let Some(file_offset) = parsed.slice_offset.checked_add(seg.fileoff) else {
            continue;
        };
        mappings.push(CoreFileMapping {
            start,
            end,
            file_offset,
            path: recorded.path.clone(),
        });
        if !seg.writable {
            read_only.push(start..end);
        }
    }
    if mappings.is_empty() {
        mappings.push(CoreFileMapping {
            start: recorded.load_address,
            end: recorded.load_address.saturating_add(1),
            file_offset: parsed.slice_offset,
            path: recorded.path.clone(),
        });
    }
    mappings.sort_by_key(|mapping| mapping.start);
    let image = ImageMappings {
        path: recorded.path.clone(),
        mappings,
    };

    let recorded_uuid = recorded_macho_uuid(core, recorded)?;
    let evidence = match (recorded_uuid, parsed.uuid) {
        (Some(expected), Some(actual)) if expected == actual => MachoEvidence::BuildId,
        (Some(_), Some(_)) => MachoEvidence::Mismatch("the Mach-O LC_UUID differs".to_owned()),
        (Some(_), None) => MachoEvidence::Mismatch("the Mach-O file has no LC_UUID".to_owned()),
        (None, _) => compare_macho_read_only(core, &image, &read_only, file)?,
    };

    Ok(MachoVerification::Placed {
        image,
        load_bias,
        evidence,
        read_only,
    })
}

fn compare_macho_read_only(
    core: &CoreDump,
    image: &ImageMappings,
    read_only: &[Range<u64>],
    file: &[u8],
) -> Result<MachoEvidence, CoreError> {
    let mut compared = 0_u64;
    for mapping in &image.mappings {
        for ro in read_only {
            let ro_start = mapping.start.max(ro.start);
            let ro_end = mapping.end.min(ro.end);
            if ro_start >= ro_end {
                continue;
            }
            for (saved_start, saved_end) in core.saved_ranges() {
                let start = ro_start.max(saved_start);
                let end = ro_end.min(saved_end);
                if start >= end {
                    continue;
                }
                let mut current = start;
                while current < end {
                    let count = (end - current).min(CONTENT_COMPARE_CHUNK);
                    let file_off = mapping.file_offset.saturating_add(current - mapping.start);
                    let Some(expected) = usize::try_from(file_off)
                        .ok()
                        .zip(usize::try_from(count).ok())
                        .and_then(|(s, n)| file.get(s..s.checked_add(n)?))
                    else {
                        return Ok(MachoEvidence::Mismatch(
                            "a Mach-O segment lies outside the file".to_owned(),
                        ));
                    };
                    let mut saved = vec![0_u8; expected.len()];
                    match core.read_saved(current, &mut saved) {
                        Ok(()) => {}
                        Err(CoreMemoryError::Unavailable) => break,
                        Err(CoreMemoryError::Io(error)) => return Err(error.into()),
                    }
                    if let Some(diff) = saved
                        .iter()
                        .zip(expected)
                        .position(|(left, right)| left != right)
                    {
                        return Ok(MachoEvidence::Mismatch(format!(
                            "saved read-only bytes differ from the Mach-O file at {:#x}",
                            current + diff as u64
                        )));
                    }
                    compared += count;
                    current += count;
                }
            }
        }
    }
    if compared == 0 {
        Ok(MachoEvidence::Unverifiable)
    } else {
        Ok(MachoEvidence::SavedContent { compared })
    }
}

enum MachoExamined {
    Proven(ImageFile),
    Rejected(Rejected<PlacedFile>),
}

fn examine_macho(
    core: &CoreDump,
    recorded: &MachoCoreImage,
    file: ModuleFile,
) -> EngineResult<MachoExamined> {
    let ModuleFile {
        path, data, inode, ..
    } = file;
    let data: Arc<[u8]> = data.into();
    let (image, load_bias, evidence, read_only) = match verify_macho_file(core, recorded, &data)? {
        MachoVerification::Placed {
            image,
            load_bias,
            evidence,
            read_only,
        } => (image, load_bias, evidence, read_only),
        MachoVerification::Unplaced(detail) => {
            return Ok(MachoExamined::Rejected(Rejected {
                path,
                rejection: Rejection::Unplaced(detail),
            }));
        }
    };

    let placed = PlacedFile {
        path: path.clone(),
        data,
        inode,
        image,
        load_bias,
        read_only,
    };

    match evidence {
        MachoEvidence::BuildId => Ok(MachoExamined::Proven(
            placed.with_identity(ModuleIdentity::BuildId),
        )),
        MachoEvidence::SavedContent { compared } => Ok(MachoExamined::Proven(
            placed.with_identity(ModuleIdentity::SavedContent {
                compared_bytes: compared,
            }),
        )),
        MachoEvidence::Mismatch(detail) => Ok(MachoExamined::Rejected(Rejected {
            path,
            rejection: Rejection::Mismatch(placed, detail),
        })),
        MachoEvidence::Unverifiable => Ok(MachoExamined::Rejected(Rejected {
            path,
            rejection: Rejection::Unverifiable(placed),
        })),
    }
}

fn resolve_macho_image(
    core: &CoreDump,
    recorded: &MachoCoreImage,
    candidate_files: impl Iterator<Item = EngineResult<ModuleFile>>,
    allow: bool,
) -> EngineResult<Option<ImageFile>> {
    let mut examined = BTreeSet::new();
    let mut rejected = Vec::new();

    for candidate in candidate_files {
        let candidate = candidate?;
        if !examined.insert(candidate.path.clone()) {
            continue;
        }
        let searched = candidate.searched;
        match examine_macho(core, recorded, candidate)? {
            MachoExamined::Proven(file) => return Ok(Some(file)),
            MachoExamined::Rejected(candidate) if allow || !searched => rejected.push(candidate),
            MachoExamined::Rejected(_) => {}
        }
    }

    Ok(choose_unproven(rejected, allow)?.map(|(file, identity)| file.with_identity(identity)))
}

fn pick_main_image_index(
    images: &[MachoCoreImage],
    explicit_file: Option<&ModuleFile>,
) -> Option<usize> {
    if images.is_empty() {
        return None;
    }
    if let Some(explicit) = explicit_file {
        if let Some(uuid) = macho_uuid(&explicit.data)
            && let Some(idx) = images.iter().position(|img| img.uuid == Some(uuid))
        {
            return Some(idx);
        }
        if let Some(idx) = images
            .iter()
            .position(|img| img.filetype == Some(macho::MH_EXECUTE))
        {
            return Some(idx);
        }
        if let Some(name) = explicit.path.file_name()
            && let Some(idx) = images
                .iter()
                .position(|img| img.path.file_name() == Some(name))
        {
            return Some(idx);
        }
        return Some(0);
    }

    if let Some(idx) = images
        .iter()
        .position(|img| img.filetype == Some(macho::MH_EXECUTE))
    {
        return Some(idx);
    }
    if let Some(idx) = images.iter().position(|img| {
        let s = img.path.to_string_lossy();
        !s.is_empty()
            && s != "/usr/lib/dyld"
            && !s.starts_with("/System/Library/")
            && !s.starts_with("/usr/lib/system/")
    }) {
        return Some(idx);
    }
    Some(0)
}

pub(super) fn collect_active_code_addresses(core: &CoreDump) -> Vec<u64> {
    let mut addrs = Vec::new();
    for thread in &core.threads {
        let Some(regs) = thread.registers.as_aarch64() else {
            continue;
        };
        addrs.push(core.strip_address(regs.pc));
        if regs.lr != 0 {
            addrs.push(core.strip_address(regs.lr));
        }
        let mut fp = regs.fp;
        for _ in 0..MAX_FRAME_CHAIN_DEPTH {
            if fp == 0 || (fp & 7) != 0 {
                break;
            }
            let mut pair = [0_u8; 16];
            if core.read_saved(fp, &mut pair).is_err() {
                break;
            }
            let Ok(next_fp) = u64_at(&pair, 0) else {
                break;
            };
            let Ok(saved_lr) = u64_at(&pair, 8) else {
                break;
            };
            if saved_lr != 0 {
                addrs.push(core.strip_address(saved_lr));
            }
            if next_fp <= fp {
                break;
            }
            fp = next_fp;
        }
    }
    addrs.sort_unstable();
    addrs.dedup();
    addrs
}

pub(super) fn resolve_macho_modules(
    core: &CoreDump,
    options: &CoreDumpOptions,
) -> EngineResult<ResolvedModules> {
    let locator = ModuleLocator::new(options.sysroot.as_deref(), &options.module_paths)?;
    let images = core.macho_images();

    let explicit = options
        .executable
        .as_deref()
        .map(open_explicit)
        .transpose()?;

    let main_idx = pick_main_image_index(images, explicit.as_ref()).ok_or_else(|| {
        Error::CoreExecutableUnavailable("the Mach-O core dump records no loaded images".to_owned())
    })?;
    let main_recorded = images
        .get(main_idx)
        .ok_or_else(|| Error::CoreExecutableUnavailable("no main Mach-O image".to_owned()))?;
    let main_uuid = recorded_macho_uuid(core, main_recorded)?;
    let allow = options.allow_module_mismatch;

    let main_file = match explicit {
        Some(file) => resolve_macho_image(core, main_recorded, std::iter::once(Ok(file)), allow)?,
        None => resolve_macho_image(
            core,
            main_recorded,
            candidates(
                &locator,
                &main_recorded.path,
                main_uuid.as_ref().map(<[u8; 16]>::as_slice),
            ),
            allow,
        )?,
    }
    .ok_or_else(|| {
        let recorded = main_uuid
            .map(|uuid| format!(" (UUID {})", hex(&uuid)))
            .unwrap_or_default();
        Error::CoreExecutableUnavailable(format!(
            "{}{recorded} {}; supply the executable explicitly",
            main_recorded.path.display(),
            locator.absence()
        ))
    })?;

    let mut debug_files = options.debug_files.clone();
    if let Some(sysroot) = &options.sysroot {
        debug_files.directories.push(sysroot.join("usr/lib/debug"));
    }
    let search = crate::runtime_extensions::with_default_extensions(
        crate::debug_info::DebugFileSearch::new(&debug_files),
    );
    let main_debug =
        crate::debug_info::load_program_static(&main_file.path, &main_file.data, &search)?;
    crate::debug_info::check_architecture_for(
        main_debug.image.target(),
        core.target().architecture,
    )?;

    let main_image = main_file.image.clone();
    let main_loaded = LoadedModule::main(main_debug.image.id(), main_file.load_bias);
    let modules = vec![core_module(
        &main_image,
        main_uuid.map(|u| u.to_vec()),
        loaded_state(main_loaded, &main_file),
    )];
    let active_addrs = collect_active_code_addresses(core);
    let mut sorted_bases: Vec<u64> = images.iter().map(|img| img.load_address).collect();
    sorted_bases.sort_unstable();
    sorted_bases.dedup();
    let mut library_ctx = MachoLibraryResolver {
        core,
        locator: &locator,
        search: &search,
        allow,
        image_count: images.len(),
        active_addrs: &active_addrs,
        sorted_bases: &sorted_bases,
        shared_cache: OnceCell::new(),
        libraries: Vec::new(),
        memory_modules: Vec::new(),
        modules,
    };

    for (index, image) in images.iter().enumerate() {
        if index != main_idx {
            library_ctx.resolve_one(image)?;
        }
    }

    Ok(ResolvedModules {
        main_image,
        main_file,
        main_debug,
        libraries: library_ctx.libraries,
        memory_modules: library_ctx.memory_modules,
        modules: library_ctx.modules,
    })
}

struct MachoLibraryResolver<'a> {
    core: &'a CoreDump,
    locator: &'a ModuleLocator,
    search: &'a crate::debug_info::DebugFileSearch,
    allow: bool,
    image_count: usize,
    active_addrs: &'a [u64],
    sorted_bases: &'a [u64],
    shared_cache: OnceCell<Option<SharedCache>>,
    libraries: Vec<LibraryImage>,
    memory_modules: Vec<MemoryModule>,
    modules: Vec<crate::protocol::CoreModule>,
}

impl MachoLibraryResolver<'_> {
    fn next_module_number(&self) -> EngineResult<u32> {
        u32::try_from(self.libraries.len() + self.memory_modules.len() + 1)
            .map_err(|_| backend_error(TargetError::ModuleIdExhausted))
    }

    fn resolve_one(&mut self, image: &MachoCoreImage) -> EngineResult<()> {
        let build_id = recorded_macho_uuid(self.core, image)?;
        let fallback_mappings = image.to_image_mappings();

        let disk_found = if image.path.as_os_str().is_empty() && build_id.is_none() {
            None
        } else {
            resolve_macho_image(
                self.core,
                image,
                candidates(
                    self.locator,
                    &image.path,
                    build_id.as_ref().map(<[u8; 16]>::as_slice),
                ),
                self.allow,
            )?
        };

        if let Some(file) = disk_found {
            let number = self.next_module_number()?;
            let image_id = ModuleImageId::new(number);
            let debug = crate::debug_info::load_module_bytes(
                &file.path,
                &file.data,
                image_id,
                self.search,
            )?;
            let loaded = LoadedModule {
                id: ModuleId::new(number),
                image: image_id,
                load_bias: file.load_bias,
                window: None,
            };
            self.modules.push(core_module(
                &fallback_mappings,
                build_id.map(|u| u.to_vec()),
                loaded_state(loaded, &file),
            ));
            self.libraries.push(LibraryImage {
                image: file.image.clone(),
                file,
                loaded,
                debug,
            });
            return Ok(());
        }

        if self.try_load_from_shared_cache(image, build_id, &fallback_mappings)? {
            return Ok(());
        }

        self.modules.push(core_module(
            &fallback_mappings,
            build_id.map(|u| u.to_vec()),
            CoreModuleState::Missing,
        ));
        Ok(())
    }

    fn try_load_from_shared_cache(
        &mut self,
        image: &MachoCoreImage,
        build_id: Option<[u8; 16]>,
        fallback_mappings: &ImageMappings,
    ) -> EngineResult<bool> {
        let Some(path_str) = image.path.to_str() else {
            return Ok(false);
        };
        let next_base = self
            .sorted_bases
            .iter()
            .copied()
            .find(|&addr| addr > image.load_address)
            .unwrap_or(u64::MAX);
        let on_stack = self
            .active_addrs
            .iter()
            .any(|&addr| addr >= image.load_address && addr < next_base);
        let should_try_cache =
            self.image_count <= 16 || on_stack || ESSENTIAL_SHARED_CACHE_DYLIBS.contains(&path_str);
        if !should_try_cache {
            return Ok(false);
        }

        let Some(cache) = self
            .shared_cache
            .get_or_init(SharedCache::open_system)
            .as_ref()
        else {
            return Ok(false);
        };
        let number = self.next_module_number()?;
        let image_id = ModuleImageId::new(number);
        let Ok(debug) = cache.load_image(path_str, image_id) else {
            return Ok(false);
        };
        let Some(slide) = image
            .load_address
            .checked_sub(debug.image.address_range().start.get())
        else {
            return Ok(false);
        };
        let loaded = LoadedModule {
            id: ModuleId::new(number),
            image: image_id,
            load_bias: LoadBias::new(slide),
            window: None,
        };
        let state = CoreModuleState::Loaded {
            module: crate::LoadedModuleRecord {
                module: loaded,
                path: Arc::new(image.path.clone()),
            },
            identity: ModuleIdentity::Unverified,
        };
        self.modules.push(core_module(
            fallback_mappings,
            build_id.map(|u| u.to_vec()),
            state,
        ));
        self.memory_modules.push(MemoryModule {
            recorded_path: image.path.clone(),
            loaded,
            debug,
        });
        Ok(true)
    }
}

pub(super) fn fuzz_modules(core: &CoreDump, data: &[u8]) -> Vec<FileBacking> {
    let data_arc: Arc<[u8]> = Arc::from(data);
    let mut backings = Vec::new();
    for image in core.macho_images() {
        let _ = recorded_macho_uuid(core, image);
        if let Ok(MachoVerification::Placed {
            image, read_only, ..
        }) = verify_macho_file(core, image, &data_arc)
        {
            backings.extend(FileBacking::for_image(&image, &data_arc, &read_only));
        }
    }
    backings
}
