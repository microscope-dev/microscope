//! OS-neutral module registry updates, dynamic-loader `link_map` traversal,
//! and TLS module discovery for `Controller<P>` and `PostMortemSession`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::Range;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use object::{Object, ObjectSegment};

use crate::core_file::vdso::VDSO_NAME;
use crate::debug_info::DebugInfo;
use crate::protocol::DebuggerEvent;
use crate::target::tls::CLibrary;
use crate::target::traits::{LiveTraceOps, ModuleMapping, TargetRead};
use crate::{
    Error, ImageAddress, LoadBias, LoadedModule, ModuleImageId, Result, ThreadId, VirtualAddress,
};

use super::breakpoints::MovedCode;
use super::{Controller, RuntimeModule, TargetError, backend_error};

pub(crate) fn locate_tls_modules_in(
    c_library: CLibrary,
    main_id: crate::ModuleId,
    modules: &mut BTreeMap<crate::ModuleId, RuntimeModule>,
    link_maps: &[(LoadBias, VirtualAddress)],
) {
    let has_tls = modules
        .values()
        .map(|module| {
            (
                module.loaded.load_bias,
                module.image.has_thread_local_storage(),
            )
        })
        .collect();
    let Some(main) = modules.get(&main_id) else {
        return;
    };
    let main_load_bias = main.loaded.load_bias;
    let tls_modules = c_library.tls_modules(link_maps, main_load_bias, &has_tls);

    for module in modules.values_mut() {
        module.tls = tls_modules.get(&module.loaded.load_bias).copied();
    }
}

type NewModule = (PathBuf, LoadBias, crate::ModuleId, ModuleImageId);

pub fn locate_tls_modules<P: TargetRead>(
    ctrl: &mut Controller<P>,
    link_maps: &[(LoadBias, VirtualAddress)],
) {
    ctrl.modules.locate_tls(link_maps);
}

pub fn unregister_module<P: TargetRead>(ctrl: &mut Controller<P>, id: crate::ModuleId) {
    let Some(module) = ctrl.modules.loaded.remove(&id) else {
        return;
    };

    ctrl.views.evict_module(id);
    let image = module.loaded.image;
    if !ctrl
        .modules
        .loaded
        .values()
        .any(|m| m.loaded.image == image)
    {
        ctrl.views.evict_image(image);
        ctrl.runtimes.models.get_mut().remove(&image);
        ctrl.modules
            .landing_pad_cache
            .get_mut()
            .retain(|&(cached_image, _), _| cached_image != image);
    }

    ctrl.bump_revision();
    let _ = ctrl.events.send(DebuggerEvent::ModuleUnloaded {
        revision: ctrl.revision,
        module: crate::LoadedModuleRecord {
            module: module.loaded,
            path: Arc::new(module.image.path().to_owned()),
        },
    });
}

pub fn reset_runtime_modules<P: TargetRead>(ctrl: &mut Controller<P>) {
    let dynamic = ctrl
        .modules
        .loaded
        .keys()
        .copied()
        .filter(|id| *id != ctrl.modules.main.id)
        .collect::<Vec<_>>();

    for id in dynamic {
        unregister_module(ctrl, id);
    }
    ctrl.modules.code_copies.clear();
    ctrl.modules.mapped.clear();

    let Some(main) = ctrl.modules.loaded.get_mut(&ctrl.modules.main.id) else {
        return;
    };

    main.loaded.load_bias = LoadBias::default();
    main.tls = None;

    if super::libraries::drop_library_locations(ctrl) {
        ctrl.bump_revision();
        let _ = ctrl.events.send(DebuggerEvent::BreakpointsChanged {
            revision: ctrl.revision,
        });
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ModuleRefresh {
    pub(crate) changed: bool,
    pub(crate) lost_locations: bool,
}

pub fn refresh_modules<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<ModuleRefresh> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;

    let tid = inferior.memory_thread();
    let main_loaded = inferior.loaded_module;
    let link_maps = loader_link_maps(&ctrl.ptrace, tid, &ctrl.modules.main.image, main_loaded)?;
    let mappings = ctrl.ptrace.module_mappings(tid)?;
    let mut observed = observe_files(ctrl, mappings.files, mappings.headers, &link_maps);
    let moved = moved_code(ctrl, &observed, mappings.vdso.as_ref());
    let lost_locations = super::breakpoints::reconcile_sites(ctrl, &moved)?;
    let (vdso, vdso_image) = super::vdso::observe_vdso(ctrl, tid, mappings.vdso.as_ref()).unzip();
    observed.extend(vdso);
    let mut vdso_image = vdso_image.flatten();
    let anonymous_code = mappings.anonymous_code;
    let (jit, jit_objects) = super::jit_objects::observe_jit_objects(ctrl, tid);
    observed.extend(jit);
    observed.sort();
    observed.dedup();

    let observed_modules = observed.iter().cloned().collect::<BTreeSet<_>>();
    let anonymous_modules = super::code_copies::anonymous_code_modules(ctrl);
    let unloaded = ctrl
        .modules
        .loaded
        .iter()
        .filter(|(id, module)| {
            **id != ctrl.modules.main.id
                && !anonymous_modules.contains(id)
                && !observed_modules
                    .contains(&(module.image.path().to_owned(), module.loaded.load_bias))
        })
        .map(|(id, _)| *id)
        .collect::<Vec<_>>();

    let mut changed = lost_locations || !unloaded.is_empty();
    for id in unloaded {
        unregister_module(ctrl, id);
    }

    let new = number_new_modules(ctrl, observed)?;
    let mut loads = load_observed(ctrl, &new, vdso_image.take(), jit_objects).into_iter();

    for (path, load_bias, module_id, image_id) in new {
        let debug = match loads
            .next()
            .ok_or_else(|| Error::internal("a load for each new module"))?
        {
            Ok(debug) => debug,

            #[cfg_attr(
                not(debug_assertions),
                expect(unused_variables, reason = "only recorded")
            )]
            Err(error) => {
                record!("module {} is undescribed: {error}", path.display());
                continue;
            }
        };

        changed = true;

        let loaded = LoadedModule {
            id: module_id,
            image: image_id,
            load_bias,
            window: None,
        };

        ctrl.modules.loaded.insert(
            module_id,
            RuntimeModule {
                loaded,
                image: debug.image,
                unwind: debug.unwind,
                variables: debug.variables,
                tls: None,
            },
        );
        ctrl.bump_revision();
        let _ = ctrl.events.send(DebuggerEvent::ModuleLoaded {
            revision: ctrl.revision,
            module: crate::LoadedModuleRecord {
                module: loaded,
                path: Arc::new(path),
            },
        });
    }

    let main = ctrl
        .modules
        .loaded
        .get_mut(&main_loaded.id)
        .ok_or_else(|| Error::internal("the main module is registered"))?;
    if main.loaded != main_loaded {
        changed = true;
    }
    main.loaded = main_loaded;
    locate_tls_modules(ctrl, &link_maps);
    let file_code: Vec<Range<u64>> = mappings.file_code.values().flatten().cloned().collect();
    if super::code_copies::observe_code_copies(ctrl, tid, &anonymous_code, &file_code) {
        changed = true;
    }
    Ok(ModuleRefresh {
        changed,
        lost_locations,
    })
}

fn observe_files<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    files: Vec<ModuleMapping>,
    headers: Vec<ModuleMapping>,
    link_maps: &[(LoadBias, VirtualAddress)],
) -> Vec<(PathBuf, LoadBias)> {
    let mut observed = Vec::<(PathBuf, LoadBias)>::new();
    let mut known = std::mem::take(&mut ctrl.modules.mapped);
    let mut mapped_modules = BTreeMap::new();
    let mut identify = |mapping: ModuleMapping| {
        let module = known
            .remove(&mapping)
            .or_else(|| ctrl.ptrace.identify_module(&mapping))?;
        mapped_modules.insert(mapping, module.clone());
        Some(module)
    };

    let executable_inode = ctrl.modules.main.identity.inode;

    let code_less = headers
        .into_iter()
        .filter(|mapping| {
            let first_page = VirtualAddress::new(mapping.start);
            link_maps
                .iter()
                .any(|&(bias, _)| bias.load(ImageAddress::new(0)) == Some(first_page))
                && !files.iter().any(|file| file.inode == mapping.inode)
        })
        .collect::<Vec<_>>();

    for mapping in files.into_iter().chain(code_less) {
        if mapping.inode == executable_inode {
            continue;
        }

        if let Some(module) = identify(mapping)
            && module.0 != *ctrl.modules.main.executable
        {
            observed.push(module);
        }
    }

    ctrl.modules.mapped = mapped_modules;
    observed
}

fn number_new_modules<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    observed: Vec<(PathBuf, LoadBias)>,
) -> Result<Vec<NewModule>> {
    let known = known_modules(ctrl);
    let unknown = observed
        .into_iter()
        .filter(|(path, load_bias)| !known.contains(&(path.as_path(), *load_bias)))
        .collect::<Vec<_>>();
    drop(known);

    let mut new = Vec::new();
    let mut bound = ctrl
        .modules
        .loaded
        .values()
        .filter(|module| module.loaded.window.is_none())
        .map(|module| module.loaded.image)
        .collect::<BTreeSet<_>>();

    for (path, load_bias) in unknown {
        let module_id = crate::ModuleId::new(ctrl.modules.next_module_id);
        ctrl.modules.next_module_id = ctrl
            .modules
            .next_module_id
            .checked_add(1)
            .ok_or_else(|| backend_error(TargetError::ModuleIdExhausted))?;
        let kept = ctrl
            .modules
            .kept
            .as_ref()
            .and_then(|kept| kept.image(&path))
            .filter(|image| !bound.contains(image));
        let image_id = if let Some(image) = kept {
            image
        } else {
            let image = crate::ModuleImageId::new(ctrl.modules.next_image_id);
            ctrl.modules.next_image_id = ctrl
                .modules
                .next_image_id
                .checked_add(1)
                .ok_or_else(|| backend_error(TargetError::ModuleImageIdExhausted))?;
            image
        };
        bound.insert(image_id);
        new.push((path, load_bias, module_id, image_id));
    }

    Ok(new)
}

fn known_modules<P: LiveTraceOps>(ctrl: &Controller<P>) -> BTreeSet<(&Path, LoadBias)> {
    ctrl.modules
        .loaded
        .values()
        .map(|module| (module.image.path(), module.loaded.load_bias))
        .collect()
}

pub fn moved_code_now<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    tid: ThreadId,
) -> Result<Vec<MovedCode>> {
    let mappings = ctrl.ptrace.module_mappings(tid)?;
    let files = mappings
        .files
        .iter()
        .filter(|mapping| mapping.inode != ctrl.modules.main.identity.inode)
        .filter_map(|mapping| {
            ctrl.modules
                .mapped
                .get(mapping)
                .cloned()
                .or_else(|| ctrl.ptrace.identify_module(mapping))
        })
        .filter(|(path, _)| *path != *ctrl.modules.main.executable)
        .collect::<Vec<_>>();

    Ok(moved_code(ctrl, &files, mappings.vdso.as_ref()))
}

fn moved_code<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    files: &[(PathBuf, LoadBias)],
    vdso: Option<&Range<u64>>,
) -> Vec<MovedCode> {
    let mut mapped = BTreeMap::<&Path, Vec<LoadBias>>::new();
    for (file, bias) in files {
        mapped.entry(file).or_default().push(*bias);
    }
    let known = known_modules(ctrl);

    ctrl.modules
        .loaded
        .values()
        .filter(|module| module.loaded.id != ctrl.modules.main.id)
        .filter_map(|module| {
            let path = module.image.path();
            let code = module.image.address_range();
            let bias = module.loaded.load_bias;
            let from = bias.wrapping_load(code.start)..bias.wrapping_load(code.end);
            if path.as_os_str() == VDSO_NAME {
                let to = VirtualAddress::new(vdso?.start);
                return (to != from.start).then_some(MovedCode { from, to });
            }

            let biases = mapped.get(path).map_or(&[][..], Vec::as_slice);
            if biases.contains(&bias) {
                return None;
            }

            let mut new = biases
                .iter()
                .copied()
                .filter(|&observed| !known.contains(&(path, observed)));

            match (new.next(), new.next()) {
                (Some(moved), None) => Some(MovedCode {
                    from,
                    to: moved.wrapping_load(code.start),
                }),
                _ => None,
            }
        })
        .collect()
}

fn load_observed<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    new: &[NewModule],
    mut vdso_image: Option<Vec<u8>>,
    mut jit_objects: BTreeMap<PathBuf, Vec<u8>>,
) -> Vec<Result<DebugInfo>> {
    let mut in_memory = BTreeMap::new();
    let mut files = Vec::new();

    for (index, (path, _, _, image)) in new.iter().enumerate() {
        if let Some(data) = vdso_image.take_if(|_| path.as_os_str() == VDSO_NAME) {
            let load = crate::debug_info::load_module_bytes(
                path,
                &data,
                *image,
                &crate::runtime_extensions::default_debug_file_search(),
            );
            in_memory.insert(index, load);
        } else if let Some(data) = jit_objects.remove(path) {
            let load = crate::debug_info::load_transient_bytes(path, &data, *image);
            in_memory.insert(index, load);
        } else if let Some(debug) = ctrl
            .modules
            .kept
            .as_ref()
            .and_then(|kept| kept.debug(path, *image))
        {
            in_memory.insert(index, Ok(debug));
        } else {
            files.push((path.clone(), *image));
        }
    }

    let stamps = ctrl.modules.kept.as_ref().map(|_| {
        files
            .iter()
            .map(|(path, _)| crate::backend::KeptModules::stamp(path))
            .collect::<Vec<_>>()
    });
    let loads = if files.is_empty() {
        Vec::new()
    } else {
        ctrl.ptrace.load_modules(&files, &ctrl.modules.debug_files)
    };
    if let (Some(kept), Some(stamps)) = (&ctrl.modules.kept, stamps) {
        for (((path, image), stamp), load) in files.iter().zip(stamps).zip(&loads) {
            if let (Some(stamp), Ok(debug)) = (stamp, load) {
                kept.keep(path, stamp, *image, debug);
            }
        }
    }
    let mut files = loads.into_iter();

    (0..new.len())
        .map(|index| {
            in_memory.remove(&index).unwrap_or_else(|| {
                files
                    .next()
                    .unwrap_or_else(|| Err(Error::internal("a load for each file")))
            })
        })
        .collect()
}

#[allow(dead_code)]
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

pub fn loader_link_maps(
    ptrace: &impl TargetRead,
    thread: ThreadId,
    image: &crate::ModuleImage,
    main: LoadedModule,
) -> Result<Vec<(LoadBias, VirtualAddress)>> {
    const DYNAMIC_ENTRY_SIZE: u64 = 16;
    const DT_NULL: u64 = 0;
    const DT_DEBUG: u64 = 21;
    const MAX_LINK_MAPS: usize = 1_024;

    let Some(dynamic) = image
        .sections()
        .iter()
        .find(|section| &*section.name == ".dynamic")
    else {
        return Ok(Vec::new());
    };

    let dynamic_start = main.virtual_address(dynamic.range.start)?;
    let entries = (dynamic.range.end.get() - dynamic.range.start.get()) / DYNAMIC_ENTRY_SIZE;
    let mut rendezvous = None;

    for index in 0..entries {
        let address = dynamic_start
            .get()
            .checked_add(index.saturating_mul(DYNAMIC_ENTRY_SIZE))
            .ok_or(Error::AddressOverflow)?;
        let tag = ptrace.read_word(thread, address)?;
        if tag == DT_NULL {
            break;
        }

        if tag == DT_DEBUG {
            rendezvous = Some(VirtualAddress::new(read_word_offset(
                ptrace, thread, address, 8,
            )?));
            break;
        }
    }

    let Some(rendezvous) = rendezvous.filter(|address| address.get() != 0) else {
        return Ok(Vec::new());
    };

    let mut current = VirtualAddress::new(read_word_offset(ptrace, thread, rendezvous.get(), 8)?);
    let mut visited = BTreeSet::new();
    let mut result = Vec::new();

    while current.get() != 0 {
        if result.len() == MAX_LINK_MAPS || !visited.insert(current) {
            return Err(backend_error(TargetError::LoaderRendezvous(
                "link_map traversal exceeded its bound or formed a cycle".to_owned(),
            )));
        }

        let load_bias = LoadBias::new(ptrace.read_word(thread, current.get())?);
        result.push((load_bias, current));
        current = VirtualAddress::new(read_word_offset(ptrace, thread, current.get(), 24)?);
    }

    Ok(result)
}

fn read_word_offset(
    ptrace: &impl TargetRead,
    thread: ThreadId,
    base: u64,
    offset: u64,
) -> Result<u64> {
    ptrace.read_word(
        thread,
        base.checked_add(offset).ok_or(Error::AddressOverflow)?,
    )
}

#[allow(dead_code)]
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
