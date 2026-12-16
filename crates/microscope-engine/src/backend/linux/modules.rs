use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::ops::Range;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nix::unistd::Pid;
use object::{Object, ObjectSegment};

use crate::backend::FileIdentity;
use crate::debug_info::DebugInfo;
use crate::protocol::DebuggerEvent;
use crate::{
    Error, ImageAddress, LoadBias, LoadedModule, LoadedModuleRecord, LoadedModuleSnapshot,
    ModuleImageId, Result, VirtualAddress,
};

use super::breakpoints::MovedCode;
use super::native::{InspectionOps, LinuxTraceOps};
use super::vdso::{VDSO_NAME, vdso_mapping};
use super::{Controller, LinuxError, RuntimeModule, backend_error};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ModuleMapping {
    pub path: PathBuf,
    pub inode: u64,
    pub start: u64,
    pub file_offset: u64,

    pub deleted: bool,
    pub executable: bool,
}

pub(super) fn locate_tls_modules_in(
    c_library: super::CLibrary,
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

impl<P: InspectionOps> Controller<P> {
    pub fn loaded_module(&self) -> Result<LoadedModule> {
        self.session
            .inferior()
            .map(|inferior| inferior.loaded_module)
            .ok_or(Error::NotRunning)
    }

    pub fn loaded_modules(&self) -> Result<LoadedModuleSnapshot> {
        self.session.inferior().ok_or(Error::NotRunning)?;
        Ok(LoadedModuleSnapshot {
            revision: self.revision,
            modules: self
                .modules
                .loaded
                .values()
                .map(|module| LoadedModuleRecord {
                    module: module.loaded,
                    path: Arc::new(module.image.path().to_owned()),
                })
                .collect::<Vec<_>>()
                .into(),
            main: self.modules.main.id,
        })
    }

    pub fn locate_tls_modules(&mut self, link_maps: &[(LoadBias, VirtualAddress)]) {
        self.modules.locate_tls(link_maps);
    }

    pub fn unregister_module(&mut self, id: crate::ModuleId) {
        let Some(module) = self.modules.loaded.remove(&id) else {
            return;
        };

        self.views.evict_module(id);
        let image = module.loaded.image;
        if !self
            .modules
            .loaded
            .values()
            .any(|m| m.loaded.image == image)
        {
            self.views.evict_image(image);
            self.runtimes.models.get_mut().remove(&image);
            self.modules
                .landing_pad_cache
                .get_mut()
                .retain(|&(cached_image, _), _| cached_image != image);
        }

        self.bump_revision();
        let _ = self.events.send(DebuggerEvent::ModuleUnloaded {
            revision: self.revision,
            module: crate::LoadedModuleRecord {
                module: module.loaded,
                path: Arc::new(module.image.path().to_owned()),
            },
        });
    }

    pub fn reset_runtime_modules(&mut self) {
        let dynamic = self
            .modules
            .loaded
            .keys()
            .copied()
            .filter(|id| *id != self.modules.main.id)
            .collect::<Vec<_>>();

        for id in dynamic {
            self.unregister_module(id);
        }
        self.modules.code_copies.clear();
        self.modules.mapped.clear();

        let Some(main) = self.modules.loaded.get_mut(&self.modules.main.id) else {
            return;
        };

        main.loaded.load_bias = LoadBias::default();
        main.tls = None;

        if self.drop_library_locations() {
            self.bump_revision();
            let _ = self.events.send(DebuggerEvent::BreakpointsChanged {
                revision: self.revision,
            });
        }
    }
}

impl<P: LinuxTraceOps> Controller<P> {
    pub fn refresh_modules(&mut self) -> Result<bool> {
        let inferior = self.session.inferior().ok_or(Error::NotRunning)?;

        let pid = inferior.memory_thread();
        let main_loaded = inferior.loaded_module;
        let link_maps = loader_link_maps(&self.ptrace, pid, &self.modules.main.image, main_loaded)?;
        let mappings = self.ptrace.module_mappings(pid)?;
        let mut observed = self.observe_files(mappings.files, mappings.headers, &link_maps);
        let moved = self.moved_code(&observed, mappings.vdso.as_ref());
        let lost_locations = self.reconcile_sites(&moved)?;
        let (vdso, vdso_image) = self.observe_vdso(pid, mappings.vdso.as_ref()).unzip();
        observed.extend(vdso);
        let mut vdso_image = vdso_image.flatten();
        let anonymous_code = mappings.anonymous_code;
        let (jit, jit_objects) = self.observe_jit_objects(pid);
        observed.extend(jit);
        observed.sort();
        observed.dedup();

        let observed_modules = observed.iter().cloned().collect::<BTreeSet<_>>();
        let anonymous_modules = self.anonymous_code_modules();
        let unloaded = self
            .modules
            .loaded
            .iter()
            .filter(|(id, module)| {
                **id != self.modules.main.id
                    && !anonymous_modules.contains(id)
                    && !observed_modules
                        .contains(&(module.image.path().to_owned(), module.loaded.load_bias))
            })
            .map(|(id, _)| *id)
            .collect::<Vec<_>>();

        for id in unloaded {
            self.unregister_module(id);
        }

        let new = self.number_new_modules(observed)?;
        let mut loads = self
            .load_observed(&new, vdso_image.take(), jit_objects)
            .into_iter();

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

            let loaded = LoadedModule {
                id: module_id,
                image: image_id,
                load_bias,
                window: None,
            };

            self.modules.loaded.insert(
                module_id,
                RuntimeModule {
                    loaded,
                    image: debug.image,
                    unwind: debug.unwind,
                    variables: debug.variables,
                    tls: None,
                },
            );
            self.bump_revision();
            let _ = self.events.send(DebuggerEvent::ModuleLoaded {
                revision: self.revision,
                module: crate::LoadedModuleRecord {
                    module: loaded,
                    path: Arc::new(path),
                },
            });
        }

        let main = self
            .modules
            .loaded
            .get_mut(&main_loaded.id)
            .ok_or_else(|| Error::internal("the main module is registered"))?;
        main.loaded = main_loaded;
        self.locate_tls_modules(&link_maps);
        self.observe_code_copies(pid, &anonymous_code, &mappings.file_code);
        Ok(lost_locations)
    }
}

impl<P: LinuxTraceOps> Controller<P> {
    fn observe_files(
        &mut self,
        files: Vec<ModuleMapping>,
        headers: Vec<ModuleMapping>,
        link_maps: &[(LoadBias, VirtualAddress)],
    ) -> Vec<(PathBuf, LoadBias)> {
        let mut observed = Vec::<(PathBuf, LoadBias)>::new();
        let mut known = std::mem::take(&mut self.modules.mapped);
        let mut mapped_modules = BTreeMap::new();
        let mut identify = |mapping: ModuleMapping| {
            let module = known
                .remove(&mapping)
                .or_else(|| self.ptrace.identify_module(&mapping))?;
            mapped_modules.insert(mapping, module.clone());
            Some(module)
        };

        let executable_inode = self.modules.main.identity.inode;

        // Include non-executable ELF headers listed in `link_map` (e.g. data-only
        // shared objects or libraries whose code segment has not been mapped separately).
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
                && module.0 != *self.modules.main.executable
            {
                observed.push(module);
            }
        }

        self.modules.mapped = mapped_modules;
        observed
    }

    fn number_new_modules(&mut self, observed: Vec<(PathBuf, LoadBias)>) -> Result<Vec<NewModule>> {
        let known = self.known_modules();
        let unknown = observed
            .into_iter()
            .filter(|(path, load_bias)| !known.contains(&(path.as_path(), *load_bias)))
            .collect::<Vec<_>>();
        drop(known);

        let mut new = Vec::new();

        let mut bound = self
            .modules
            .loaded
            .values()
            .filter(|module| module.loaded.window.is_none())
            .map(|module| module.loaded.image)
            .collect::<BTreeSet<_>>();

        for (path, load_bias) in unknown {
            let module_id = crate::ModuleId::new(self.modules.next_module_id);
            self.modules.next_module_id = self
                .modules
                .next_module_id
                .checked_add(1)
                .ok_or_else(|| backend_error(LinuxError::ModuleIdExhausted))?;
            let kept = self
                .modules
                .kept
                .as_ref()
                .and_then(|kept| kept.image(&path))
                .filter(|image| !bound.contains(image));
            let image_id = if let Some(image) = kept {
                image
            } else {
                let image = crate::ModuleImageId::new(self.modules.next_image_id);
                self.modules.next_image_id = self
                    .modules
                    .next_image_id
                    .checked_add(1)
                    .ok_or_else(|| backend_error(LinuxError::ModuleImageIdExhausted))?;
                image
            };
            bound.insert(image_id);
            new.push((path, load_bias, module_id, image_id));
        }

        Ok(new)
    }

    fn known_modules(&self) -> BTreeSet<(&Path, LoadBias)> {
        self.modules
            .loaded
            .values()
            .map(|module| (module.image.path(), module.loaded.load_bias))
            .collect()
    }

    pub fn moved_code_now(&self, pid: Pid) -> Result<Vec<MovedCode>> {
        let mappings = self.ptrace.module_mappings(pid)?;
        let files = mappings
            .files
            .iter()
            .filter(|mapping| mapping.inode != self.modules.main.identity.inode)
            .filter_map(|mapping| {
                self.modules
                    .mapped
                    .get(mapping)
                    .cloned()
                    .or_else(|| self.ptrace.identify_module(mapping))
            })
            .filter(|(path, _)| *path != *self.modules.main.executable)
            .collect::<Vec<_>>();

        Ok(self.moved_code(&files, mappings.vdso.as_ref()))
    }

    fn moved_code(
        &self,
        files: &[(PathBuf, LoadBias)],
        vdso: Option<&Range<u64>>,
    ) -> Vec<MovedCode> {
        let mut mapped = BTreeMap::<&Path, Vec<LoadBias>>::new();
        for (file, bias) in files {
            mapped.entry(file).or_default().push(*bias);
        }
        let known = self.known_modules();

        self.modules
            .loaded
            .values()
            .filter(|module| module.loaded.id != self.modules.main.id)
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

    fn load_observed(
        &self,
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
                    &crate::debug_info::DebugFileSearch::default(),
                );
                in_memory.insert(index, load);
            } else if let Some(data) = jit_objects.remove(path) {
                let load = crate::debug_info::load_transient_bytes(path, &data, *image);
                in_memory.insert(index, load);
            } else if let Some(debug) = self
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

        let stamps = self.modules.kept.as_ref().map(|_| {
            files
                .iter()
                .map(|(path, _)| crate::backend::KeptModules::stamp(path))
                .collect::<Vec<_>>()
        });
        let loads = if files.is_empty() {
            Vec::new()
        } else {
            self.ptrace.load_modules(&files, &self.modules.debug_files)
        };
        if let (Some(kept), Some(stamps)) = (&self.modules.kept, stamps) {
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
        .ok_or_else(|| backend_error(LinuxError::LoadBias(executable.to_owned())))
}

/// Reads `/proc/<pid>/maps`, falling back to any thread's `task/*/maps` when the
/// leader's maps file is empty (for instance, after the leader exited as a zombie).
pub fn read_maps(pid: Pid) -> std::io::Result<String> {
    let maps = fs::read_to_string(format!("/proc/{pid}/maps"))?;
    if !maps.is_empty() {
        return Ok(maps);
    }

    let Ok(threads) = fs::read_dir(format!("/proc/{pid}/task")) else {
        return Ok(maps);
    };

    Ok(threads
        .filter_map(|thread| fs::read_to_string(thread.ok()?.path().join("maps")).ok())
        .find(|maps| !maps.is_empty())
        .unwrap_or(maps))
}

pub fn module_mappings(pid: Pid) -> Result<Vec<ModuleMapping>> {
    Ok(process_mappings_in(&read_maps(pid)?)?.files)
}

#[derive(Debug, Default)]
pub struct ProcessMappings {
    pub files: Vec<ModuleMapping>,

    pub headers: Vec<ModuleMapping>,

    pub vdso: Option<Range<u64>>,

    pub anonymous_code: Vec<AnonymousCode>,

    /// Every executable file-backed range. Most hold a module's own segments,
    /// but a runtime may map a file's code again elsewhere, as V8 does when it
    /// remaps its embedded builtins beside its code range.
    pub file_code: Vec<Range<u64>>,
}

pub fn process_mappings_in(maps: &str) -> Result<ProcessMappings> {
    let (files, headers) = parse_maps(maps)?
        .into_iter()
        .filter(|mapping| mapping.executable || mapping.file_offset == 0)
        .partition(|mapping| mapping.executable);
    Ok(ProcessMappings {
        files,
        headers,
        vdso: vdso_mapping(maps),
        anonymous_code: anonymous_code(maps),
        file_code: file_code(maps),
    })
}

fn file_code(maps: &str) -> Vec<Range<u64>> {
    maps.lines()
        .filter_map(|line| {
            let mut fields = line.splitn(6, char::is_whitespace);
            let range = fields.next()?;
            let permissions = fields.next()?;
            let inode = fields.nth(2)?;
            let name = fields.next().map_or("", str::trim_start);
            if inode == "0"
                || !name.starts_with('/')
                || permissions.as_bytes().get(2) != Some(&b'x')
            {
                return None;
            }
            let (start, end) = range.split_once('-')?;
            Some(u64::from_str_radix(start, 16).ok()?..u64::from_str_radix(end, 16).ok()?)
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnonymousCode {
    pub range: Range<u64>,
    pub writable: bool,
}

fn anonymous_code(maps: &str) -> Vec<AnonymousCode> {
    maps.lines()
        .filter_map(|line| {
            let mut fields = line.splitn(6, char::is_whitespace);
            let range = fields.next()?;
            let permissions = fields.next()?;
            let inode = fields.nth(2)?;
            let name = fields.next().map_or("", str::trim_start);
            let anonymous = inode == "0" && (name.is_empty() || name.starts_with("[anon:"));
            let permissions = permissions.as_bytes();
            if !(anonymous && permissions.get(2) == Some(&b'x')) {
                return None;
            }
            let (start, end) = range.split_once('-')?;
            Some(AnonymousCode {
                range: u64::from_str_radix(start, 16).ok()?..u64::from_str_radix(end, 16).ok()?,
                writable: permissions.get(1) == Some(&b'w'),
            })
        })
        .collect()
}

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
    ptrace: &impl InspectionOps,
    pid: Pid,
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
        let tag = ptrace.read_word(pid, address)?;
        if tag == DT_NULL {
            break;
        }

        if tag == DT_DEBUG {
            rendezvous = Some(VirtualAddress::new(read_word_offset(
                ptrace, pid, address, 8,
            )?));
            break;
        }
    }

    let Some(rendezvous) = rendezvous.filter(|address| address.get() != 0) else {
        return Ok(Vec::new());
    };

    let mut current = VirtualAddress::new(read_word_offset(ptrace, pid, rendezvous.get(), 8)?);
    let mut visited = BTreeSet::new();
    let mut result = Vec::new();

    while current.get() != 0 {
        if result.len() == MAX_LINK_MAPS || !visited.insert(current) {
            return Err(backend_error(LinuxError::LoaderRendezvous(
                "link_map traversal exceeded its bound or formed a cycle".to_owned(),
            )));
        }

        let load_bias = LoadBias::new(ptrace.read_word(pid, current.get())?);
        result.push((load_bias, current));
        current = VirtualAddress::new(read_word_offset(ptrace, pid, current.get(), 24)?);
    }

    Ok(result)
}

fn read_word_offset(ptrace: &impl InspectionOps, pid: Pid, base: u64, offset: u64) -> Result<u64> {
    ptrace.read_word(pid, base.checked_add(offset).ok_or(Error::AddressOverflow)?)
}

pub fn parse_maps(maps: &str) -> Result<Vec<ModuleMapping>> {
    let mut mappings = Vec::new();

    for line in maps.lines() {
        let invalid = || backend_error(LinuxError::InvalidMapping(line.to_owned()));

        let mut fields = line.splitn(6, char::is_whitespace);
        let (Some(range), Some(permissions), Some(offset), Some(_device), Some(inode)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            return Err(invalid());
        };

        let Some(path) = fields.next().map(str::trim_start) else {
            continue;
        };

        if inode == "0" || !path.starts_with('/') {
            continue;
        }

        let (path, deleted) = path
            .strip_suffix(" (deleted)")
            .map_or((path, false), |path| (path, true));
        mappings.push(ModuleMapping {
            path: PathBuf::from(path),
            inode: inode.parse().map_err(|_| invalid())?,
            start: range
                .split_once('-')
                .and_then(|(start, _)| u64::from_str_radix(start, 16).ok())
                .ok_or_else(invalid)?,
            file_offset: u64::from_str_radix(offset, 16).map_err(|_| invalid())?,
            deleted,
            executable: permissions.contains('x'),
        });
    }

    mappings.sort();
    mappings.dedup();
    Ok(mappings)
}

pub fn mapped_module_load_bias(mapping: &ModuleMapping) -> Result<LoadBias> {
    let page_size = rustix::param::page_size() as u64;
    debug_assert!(page_size.is_power_of_two(), "a page is {page_size} bytes");
    let page_mask = !(page_size - 1);
    let file = object::ReadCache::new(fs::File::open(&mapping.path)?);
    let object =
        object::File::parse(&file).map_err(|error| Error::backend(LinuxError::Object(error)))?;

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
            .ok_or_else(|| backend_error(LinuxError::LoadBias(mapping.path.clone())));
    }

    Err(backend_error(LinuxError::LoadBias(mapping.path.clone())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::linux::code_copies;
    use crate::backend::linux::tests::watch_harness;

    #[test]
    fn reset_runtime_modules_clears_code_copies_and_mapped_modules() {
        let mut harness = watch_harness(1);
        let stale_module = crate::ModuleId::new(99);
        harness.controller.modules.code_copies.insert(
            (0x7f00_0000_0000, 0x7f00_0001_0000),
            code_copies::Copy::Runtime {
                module: stale_module,
            },
        );
        harness.controller.modules.mapped.insert(
            ModuleMapping {
                path: PathBuf::from("/opt/lib/libfoo.so"),
                inode: 42,
                start: 0x7f00_0002_0000,
                file_offset: 0,
                deleted: false,
                executable: true,
            },
            (
                PathBuf::from("/opt/lib/libfoo.so"),
                LoadBias::new(0x7f00_0002_0000),
            ),
        );

        harness.controller.reset_runtime_modules();

        assert!(harness.controller.modules.code_copies.is_empty());
        assert!(harness.controller.modules.mapped.is_empty());
    }

    #[test]
    fn unregister_module_evicts_view_runtime_and_landing_pad_caches() {
        let mut harness = watch_harness(1);
        let main = harness
            .controller
            .modules
            .loaded
            .get(&harness.controller.modules.main.id)
            .expect("main module");
        let shared_image = main.loaded.image;
        let dyn_id = crate::ModuleId::new(77);
        let dyn_image = crate::ModuleImageId::new(777);
        let dyn_module = RuntimeModule {
            loaded: LoadedModule {
                id: dyn_id,
                image: dyn_image,
                load_bias: LoadBias::new(0x10_0000),
                window: None,
            },
            image: Arc::clone(&main.image),
            unwind: Arc::clone(&main.unwind),
            variables: Arc::clone(&main.variables),
            tls: None,
        };
        harness.controller.modules.loaded.insert(dyn_id, dyn_module);

        let ty = crate::TypeReference {
            image: dyn_image,
            id: crate::TypeId::new(1),
        };
        let _ = crate::inspect::presentation::view_choice(&harness.controller.target_view(), ty);
        assert_eq!(
            harness.controller.views.cached_choice_keys(),
            vec![(dyn_id, ty)]
        );

        harness
            .controller
            .runtimes
            .models
            .get_mut()
            .insert(dyn_image, Vec::new());
        harness
            .controller
            .runtimes
            .models
            .get_mut()
            .insert(shared_image, Vec::new());
        harness
            .controller
            .modules
            .landing_pad_cache
            .get_mut()
            .insert((dyn_image, ImageAddress::new(0x100)), Arc::from([]));
        harness
            .controller
            .modules
            .landing_pad_cache
            .get_mut()
            .insert((shared_image, ImageAddress::new(0x200)), Arc::from([]));

        harness.controller.unregister_module(dyn_id);

        assert!(harness.controller.views.cached_choice_keys().is_empty());
        assert!(
            !harness
                .controller
                .runtimes
                .models
                .borrow()
                .contains_key(&dyn_image)
        );
        assert!(
            !harness
                .controller
                .modules
                .landing_pad_cache
                .borrow()
                .contains_key(&(dyn_image, ImageAddress::new(0x100)))
        );
        // Main module's image caches remain intact.
        assert!(
            harness
                .controller
                .runtimes
                .models
                .borrow()
                .contains_key(&shared_image)
        );
        assert!(
            harness
                .controller
                .modules
                .landing_pad_cache
                .borrow()
                .contains_key(&(shared_image, ImageAddress::new(0x200)))
        );
    }
}
