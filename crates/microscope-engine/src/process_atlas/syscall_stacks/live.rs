//! Live-process mapping discovery and V8 code-copy tracking for [`Stacks`].

use std::sync::Arc;

use crate::debug_info::{DebugFileSearch, runtime_code};
use crate::model::Pid;
use crate::process_atlas::hex;
use crate::target::perf_decode as decode;
use crate::target::perf_types;
use crate::{ImageAddress, LoadBias, LoadedModule, ModuleId, ModuleImageId, VirtualAddress};

use super::{Deferred, Identity, Image, LoadedImage, Mapped, Stacks};

pub(super) fn is_v8_candidate(path: &str, is_main_exec: bool) -> bool {
    if is_main_exec {
        return true;
    }
    let Some(name) = std::path::Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
    else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.contains("node")
        || lower.contains("v8")
        || lower.contains("electron")
        || lower.contains("deno")
}

pub(super) fn is_runtime_candidate(mapped: &Mapped, is_main_exec: bool) -> bool {
    if mapped.image.is_loaded() || is_v8_candidate(&mapped.path, is_main_exec) {
        return true;
    }
    if let Some(name) = std::path::Path::new(&*mapped.path)
        .file_name()
        .and_then(|name| name.to_str())
        && name.to_ascii_lowercase().contains("python")
    {
        return true;
    }
    let (has_py, _) = mapped.image.header_runtime_flags();
    has_py
}

pub(super) fn is_go_candidate(mapped: &Mapped, is_main_exec: bool) -> bool {
    if mapped.image.is_loaded() {
        return true;
    }
    let (_, has_go) = mapped.image.header_runtime_flags();
    has_go || is_main_exec
}

pub(super) fn ensure_loaded_at(mapped: &[Mapped], address: u64) -> bool {
    let Some(entry) = mapped
        .iter()
        .find(|entry| entry.start <= address && address < entry.end)
    else {
        return false;
    };
    if entry.image.is_loaded() {
        return false;
    }
    let _ = entry.image.info();
    true
}

pub(super) fn load_file_image(
    file: &std::path::Path,
    id: ModuleImageId,
    search: &DebugFileSearch,
) -> LoadedImage {
    if let Some(info) = crate::backend::load_system_cached_module(file, id) {
        return LoadedImage::new(Some(Arc::new(info)), None, None);
    }
    let Ok((opened, len)) = crate::debug_info::elf_file::open_checked(file) else {
        return LoadedImage::default();
    };
    let Ok(digest) = crate::debug_info::elf_file::streaming_digest(&opened, len) else {
        return LoadedImage::default();
    };
    let header_cache = crate::debug_info::elf_file::read_cache(&opened, len);
    let build_id = if let Some(meta) = crate::debug_info::elf::parse_elf_header_meta(&header_cache)
    {
        meta.build_id.as_deref().map(hex)
    } else {
        crate::debug_info::macho::parse_native_read_ref(&header_cache)
            .ok()
            .and_then(|obj| object::Object::build_id(&obj).ok().flatten().map(hex))
    };
    drop(header_cache);
    let loaded =
        crate::debug_info::load_profile_module_file(file, &opened, len, digest, id, search).ok();
    let deferred = loaded
        .as_ref()
        .is_some_and(|(_, deferred)| *deferred)
        .then(|| {
            Arc::new(Deferred {
                path: file.to_path_buf(),
            })
        });
    LoadedImage::new(
        loaded.map(|(info, _)| Arc::new(info)),
        Some(Arc::new(Identity {
            build_id,
            digest,
            size: len,
        })),
        deferred,
    )
}

pub(super) fn header_runtime_flags_of(file: &std::path::Path) -> (bool, bool) {
    let Ok((opened, len)) = crate::debug_info::elf_file::open_checked(file) else {
        return (false, false);
    };
    let header_cache = crate::debug_info::elf_file::read_cache(&opened, len);
    crate::debug_info::elf::parse_elf_header_meta(&header_cache).map_or((false, false), |meta| {
        (meta.has_py_runtime, meta.has_gopclntab)
    })
}

impl Stacks {
    pub fn read_maps(&mut self, process: Pid) {
        self.forget(process);
        self.cover(process, None);
    }

    pub(super) fn cover(&mut self, process: Pid, address: Option<u64>) {
        self.exited.remove(&process);
        let known = self.processes.get(&process).is_some_and(|mapped| {
            address.is_none_or(|address| {
                mapped
                    .iter()
                    .any(|mapped| mapped.start <= address && address < mapped.end)
            })
        });
        if known && !self.anonymous.contains(&process) {
            return;
        }

        let access = self.access_table.access(process.get());
        let Ok(mappings) = access.mappings() else {
            return;
        };
        self.anonymous.remove(&process);

        let mut modules = Vec::new();
        let mut unplaced = Vec::new();
        for mapping in &mappings {
            let mmap = decode::Mmap {
                pid: process,
                start: mapping.start,
                length: mapping.end - mapping.start,
                file_offset: mapping.file_offset,
                inode: Some(mapping.inode),
                executable: mapping.executable,
                path: &mapping.path,
                time: 0,
            };

            match self.module(&mmap) {
                Some(mapped) => modules.push(mapped),
                // A file's code that no segment places, such as V8's builtins
                // remapped from the binary beside its code range.
                None if mapping.executable && mapping.path.starts_with(b"/") => {
                    unplaced.push(mapping);
                }
                None => {}
            }
        }

        let anonymous: Vec<&perf_types::Mapped> = mappings
            .iter()
            .filter(|mapping| perf_types::is_anonymous(mapping))
            .collect();
        self.runtime_code(process, &access, &mut modules, &anonymous, &unplaced);
        let previous = self.processes.remove(&process).unwrap_or_default();
        modules.extend(Arc::unwrap_or_clone(previous).into_iter().filter(|mapped| {
            mapped.anonymous
                && mappings
                    .iter()
                    .all(|mapping| mapping.end <= mapped.start || mapping.start >= mapped.end)
        }));
        self.runtimes.retain(|&(of, _), _| of != process);
        self.process_interpreters.remove(&process);
        self.processes.insert(process, Arc::new(modules));
    }

    fn runtime_code(
        &mut self,
        process: Pid,
        access: &crate::process_atlas::ProcessAccess,
        modules: &mut Vec<Mapped>,
        anonymous: &[&perf_types::Mapped],
        unplaced: &[&perf_types::Mapped],
    ) {
        if anonymous.is_empty() && unplaced.is_empty() {
            return;
        }
        let v8 = modules.iter().enumerate().any(|(index, mapped)| {
            mapped.image.is_v8_if_loaded()
                || (is_v8_candidate(&mapped.path, index == 0) && mapped.image.is_v8())
        });
        if !v8 {
            return;
        }

        let sources: Vec<crate::unwind::code_copies::Source<'_, usize>> = modules
            .iter()
            .enumerate()
            .filter_map(|(index, mapped)| {
                if !mapped.image.is_v8_if_loaded() {
                    return None;
                }
                let info = mapped.image.info_if_loaded()?;
                let key = (
                    process,
                    mapped.loaded.image,
                    mapped.loaded.load_bias.get(),
                    mapped.start,
                    mapped.end,
                );
                let stored = self.cached_stored_code(key, || {
                    let keepers = mapped
                        .image
                        .code_keepers
                        .get_or_init(|| crate::backend::code_keepers(info));
                    access.stored_code_of(keepers, mapped.loaded, mapped.start..mapped.end)
                });
                Some(crate::unwind::code_copies::Source {
                    key: index,
                    image: &info.image,
                    loaded: mapped.loaded,
                    stored,
                })
            })
            .collect();
        let found: Vec<_> = anonymous
            .iter()
            .map(|mapping| (mapping, true))
            .chain(unplaced.iter().map(|mapping| (mapping, false)))
            .map(|(mapping, anonymous)| {
                let range = mapping.start..mapping.end;
                let copy = (!mapping.writable)
                    .then(|| access.copy_of_memory(&range, &sources))
                    .flatten()
                    .map(|proven| (proven.source, proven.image_start, proven.length));
                (range, copy, anonymous)
            })
            .collect();
        drop(sources);

        for (range, copy, anonymous) in found {
            if copy.is_none() && !anonymous {
                continue;
            }
            let id = ModuleId::new(self.next_module);
            self.next_module += 1;
            let mapped = if let Some((source, image_start, length)) = copy {
                #[expect(
                    clippy::indexing_slicing,
                    reason = "a source's key is its module's index, and modules only grow"
                )]
                let source = &modules[source];
                let image_end = ImageAddress::new(image_start.get().saturating_add(length));
                Mapped {
                    start: range.start,
                    end: range.start.saturating_add(length),
                    path: Arc::clone(&source.path),
                    loaded: LoadedModule {
                        id,
                        image: source.loaded.image,
                        load_bias: LoadBias::between(image_start, VirtualAddress::new(range.start)),
                        window: Some(crate::AddressRange {
                            start: image_start,
                            end: image_end,
                        }),
                    },
                    image: source.image.clone(),
                    generated: false,
                    anonymous: true,
                }
            } else {
                let Some(mapped) = self.generated(id, range) else {
                    continue;
                };
                mapped
            };
            modules.push(mapped);
        }
    }

    pub(super) fn generated(
        &mut self,
        id: ModuleId,
        range: std::ops::Range<u64>,
    ) -> Option<Mapped> {
        let path = format!("[V8 code {:#x}]", range.start);
        let image_id = self.next_image_id();
        let bounds = crate::AddressRange {
            start: ImageAddress::new(range.start),
            end: ImageAddress::new(range.end),
        };
        let info = runtime_code::load(std::path::Path::new(&path), image_id, bounds).ok()?;
        Some(Mapped {
            start: range.start,
            end: range.end,
            path: path.into(),
            loaded: LoadedModule {
                id,
                image: image_id,
                load_bias: LoadBias::new(0),
                window: None,
            },
            image: Image::new(Some(Arc::new(info)), None, None),
            generated: true,
            anonymous: true,
        })
    }

    pub(super) fn cached_stored_code(
        &mut self,
        key: (Pid, ModuleImageId, u64, u64, u64),
        load: impl FnOnce() -> Vec<(ImageAddress, ImageAddress)>,
    ) -> Vec<(ImageAddress, ImageAddress)> {
        if let Some(cached) = self.stored_code.get(&key) {
            return cached.clone();
        }
        let found = load();
        if !found.is_empty() {
            self.stored_code.insert(key, found.clone());
        }
        found
    }

    pub(super) const fn next_image_id(&mut self) -> ModuleImageId {
        let id = ModuleImageId::new(self.next_image);
        self.next_image += 1;
        id
    }

    pub(super) fn image(&mut self, file: &std::path::Path, inode: u64) -> Image {
        let key = (file.to_path_buf(), inode);
        if let Some(image) = self.images.get(&key) {
            return image.clone();
        }

        let id = self.next_image_id();
        let image = Image::lazy(file.to_path_buf(), id, self.search.clone());
        self.images.insert(key, image.clone());
        image
    }
}
