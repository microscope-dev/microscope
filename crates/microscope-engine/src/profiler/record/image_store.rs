use std::collections::BTreeSet;

use std::path::PathBuf;
use std::sync::Arc;

use super::super::collector::Found;
use super::super::jit::{JitCode, Stale};
use super::super::probes::{self};
use super::held::{Batches, RecordAt};
use crate::capture::records::{Mapping, MarkerKind};
use crate::profiler::perf_decode as decode;
use crate::profiler::perf_types as perf;

use crate::debug_info::{DebugInfo, gdb_jit};
use crate::model::Pid;
use crate::unwind::sample::SampledFrame;
use crate::{ImageAddress, LoadBias, LoadedModule, ModuleId, ModuleImageId};

use super::state::{DebugLoading, DeferredImage, Image, Loads, Mapped, Pending, PendingSource};
#[cfg(debug_assertions)]
use super::test_hold;
use super::{
    Processor, hex, image_of, image_of_mut, is_dynamic_linker, is_jsc_binary, load_pending_source,
    match_exited_v8_builtin_copy, record_at,
};
use crate::process_atlas::uncover;

pub(super) fn cached_stored_code<K: Copy + Eq + std::hash::Hash>(
    cache: &mut foldhash::HashMap<K, Vec<(ImageAddress, ImageAddress)>>,
    key: K,
    load: impl FnOnce() -> Vec<(ImageAddress, ImageAddress)>,
) -> &[(ImageAddress, ImageAddress)] {
    match cache.entry(key) {
        std::collections::hash_map::Entry::Occupied(slot) => slot.into_mut().as_slice(),
        std::collections::hash_map::Entry::Vacant(slot) => {
            let found = load();
            if found.is_empty() {
                &[]
            } else {
                slot.insert(found).as_slice()
            }
        }
    }
}

impl Processor {
    #[expect(
        clippy::too_many_lines,
        reason = "handles ELF, JIT, probe, and post-exec mapping registration together"
    )]
    pub(super) fn mmap(&mut self, mmap: &decode::Mmap<'_>) {
        if mmap.executable && crate::debug_info::jitdump::is_jitdump_path(mmap.path) {
            let path = String::from_utf8_lossy(mmap.path).into_owned();
            let state = self.modules.processes.entry(mmap.pid).or_default();
            state.jit.set_recorded_since(self.modules.recorded_since);
            state.jit.identify_if_needed(mmap.pid.get());
            state.jit.register_jitdump(path);
            return;
        }

        let end = mmap.start.saturating_add(mmap.length);
        let process = self.sink.builder.process(mmap.pid, mmap.time.cast_signed());
        if self.sink.root_exec_awaiting_mmap
            && self.sink.root_pid == Some(mmap.pid)
            && mmap.executable
            && !mmap.path.is_empty()
            && !perf::is_vdso(mmap)
            && !perf::is_anonymous_code(mmap)
        {
            let path = String::from_utf8_lossy(mmap.path);
            if let Some(name) = std::path::Path::new(path.as_ref())
                .file_name()
                .and_then(|file| file.to_str())
                .filter(|name| !name.is_empty() && !is_dynamic_linker(name))
            {
                self.sink.builder.setting("executed", name);
                self.sink.root_exec_awaiting_mmap = false;
            }
        }
        let image = if perf::is_vdso(mmap) {
            self.vdso().map(|(image, link)| {
                let start = crate::VirtualAddress::new(mmap.start);
                (image, LoadBias::between(ImageAddress::new(link), start))
            })
        } else {
            crate::backend::identify_mmap(mmap).map(|(file, bias)| {
                let path = PathBuf::from(String::from_utf8_lossy(mmap.path).into_owned());
                let defer = self.reorder.loads == Loads::AfterProbes;
                (self.image(path, &file, mmap.inode, defer), bias)
            })
        };

        if let Some((image, bias)) = image {
            self.found_probes_in(mmap, image, bias);
            if image_of(&self.modules.images, image).pending.is_some() {
                self.reorder.stopped = Some(image);
                return;
            }
        }

        let state = self.modules.processes.entry(mmap.pid).or_default();
        let images = &self.modules.images;
        let replaces_module = state.mapped.iter().any(|mapped| {
            let image = image_of(images, mapped.image);
            mapped.start < end && mmap.start < mapped.end && !image.anonymous && !image.generated
        });

        uncover(state.mapped.edit(), mmap.start, end);
        state.before_v8 = std::mem::take(&mut state.before_v8)
            .into_iter()
            .flat_map(|code| {
                [
                    code.start..code.end.min(mmap.start),
                    code.start.max(end)..code.end,
                ]
            })
            .filter(|piece| !piece.is_empty())
            .collect();
        state.before_jsc = std::mem::take(&mut state.before_jsc)
            .into_iter()
            .flat_map(|code| {
                [
                    code.start..code.end.min(mmap.start),
                    code.start.max(end)..code.end,
                ]
            })
            .filter(|piece| !piece.is_empty())
            .collect();
        if image.is_some() || replaces_module {
            state.mappings += 1;
            self.stats.thread_changes += 1;
        }
        state.jit.set_recorded_since(self.modules.recorded_since);
        state.jit.identify_if_needed(mmap.pid.get());
        state
            .jit
            .mapped(mmap.start, end, perf::is_anonymous_code(mmap), mmap.time);

        let Some((image, bias)) = image else {
            let carries_v8 = state
                .mapped
                .iter()
                .any(|mapped| image_of(&self.modules.images, mapped.image).v8);
            let carries_jsc = state.is_jsc;
            if perf::is_anonymous_code(mmap) {
                if carries_v8 {
                    self.v8_code(mmap.pid, mmap.time, mmap.start..end, true);
                } else if carries_jsc {
                    self.jsc_code(mmap.pid, mmap.time, mmap.start..end);
                } else {
                    state.before_v8.push(mmap.start..end);
                    state.before_jsc.push(mmap.start..end);
                }
            } else if mmap.executable && carries_v8 {
                // A file's code that no segment places, such as V8's builtins
                // remapped from the binary beside its code range.
                self.v8_code(mmap.pid, mmap.time, mmap.start..end, false);
            }
            return;
        };

        let loaded = LoadedModule {
            id: ModuleId::new(self.modules.next_module),
            image: image_of(&self.modules.images, image).id,
            load_bias: bias,
            window: None,
        };

        self.modules.next_module += 1;

        state.mapped.edit().push(Mapped {
            start: mmap.start,
            end,
            image,
            loaded,
        });
        self.sink.builder.mapping(Mapping {
            process,
            module: image_of(&self.modules.images, image).module,
            start: mmap.start,
            end,
            file_offset: mmap.file_offset,
            bias: bias.get(),
            time: mmap.time.cast_signed(),
        });

        let state = self.modules.processes.entry(mmap.pid).or_default();
        let img = image_of(&self.modules.images, image);
        let is_v8 = img.v8;
        let is_jsc = !is_v8 && (img.bun || is_jsc_binary(mmap.path));
        state.is_jsc |= is_jsc;
        state.jit.names_only |= is_v8;
        let carries_v8 = !state.before_v8.is_empty() && is_v8;
        if carries_v8 {
            for code in std::mem::take(&mut state.before_v8) {
                self.v8_code(mmap.pid, mmap.time, code, true);
            }
        } else if is_jsc && !state.before_jsc.is_empty() {
            for code in std::mem::take(&mut state.before_jsc) {
                self.jsc_code(mmap.pid, mmap.time, code);
            }
        }
    }

    pub(super) fn found_probes_in(
        &mut self,
        mmap: &decode::Mmap<'_>,
        image: usize,
        bias: LoadBias,
    ) {
        if let Some(table) = &image_of(&self.modules.images, image).probes
            && self.probes.probes_mapped.insert((mmap.pid, image))
        {
            let found = Found {
                module: image_of(&self.modules.images, image).module,
                path: String::from_utf8_lossy(mmap.path).into(),
                bias,
                table: Arc::clone(table),
            };

            self.probes.probes_found.push((mmap.pid, found));
        }
    }

    pub(super) fn vdso(&mut self) -> Option<(usize, u64)> {
        if self.modules.vdso_read {
            return self.modules.vdso;
        }

        self.modules.vdso_read = true;
        let vdso = crate::backend::own_vdso().map(|(data, link)| {
            (
                self.add_image(std::path::Path::new("[vdso]"), Some(data)),
                link,
            )
        });
        self.modules.vdso = vdso;
        vdso
    }

    pub(super) fn image(
        &mut self,
        path: PathBuf,
        file: &std::path::Path,
        inode: Option<u64>,
        defer: bool,
    ) -> usize {
        let ino = inode.unwrap_or(0);
        let key = (path, ino);
        let existing = self.modules.image_index.get(&key).copied().or_else(|| {
            (ino != 0)
                .then(|| std::fs::canonicalize(file).ok())
                .flatten()
                .and_then(|canon| self.modules.image_index.get(&(canon, ino)).copied())
                .inspect(|&image| {
                    self.modules.image_index.insert(key.clone(), image);
                })
        });
        let image = if let Some(image) = existing {
            image
        } else {
            let _span = crate::span!("record image", "{}", file.display());
            let source = if crate::backend::in_system_cache(file) {
                None
            } else {
                match crate::debug_info::elf_file::open_checked(file) {
                    Ok((opened, len)) => Some(PendingSource::File(opened, len)),
                    Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                        self.sink.builder.setting(
                            &format!("image {}", key.0.display()),
                            &format!("not read: permission denied reading {}", key.0.display()),
                        );
                        None
                    }
                    Err(_) => None,
                }
            };
            let image = self.register_image(&key.0, source);
            self.modules.image_index.insert(key, image);
            image
        };

        if !defer {
            self.complete_image(image);
        }
        image
    }

    pub(super) fn add_image(&mut self, path: &std::path::Path, data: Option<Vec<u8>>) -> usize {
        let image = self.register_image(path, data.map(PendingSource::Bytes));
        self.complete_image(image);
        image
    }

    pub const fn stopped_at_load(&self) -> bool {
        self.reorder.stopped.is_some()
    }

    #[cfg(test)]
    pub(super) fn images_pending(&self) -> bool {
        self.modules
            .images
            .iter()
            .any(|image| image.pending.is_some())
    }

    pub(super) fn find_probes_ahead(
        &mut self,
        mappings: &[(u64, usize)],
        records: &[RecordAt],
        batches: &Batches,
        watermark: Option<u64>,
    ) {
        let mut executed = BTreeSet::new();
        for &(time, index) in mappings {
            if watermark.is_some_and(|watermark| time > watermark) {
                break;
            }

            match batches.decode_of(record_at(records, index), &[]) {
                Some(Ok(decode::Record::Comm {
                    pid, exec: true, ..
                })) => {
                    executed.insert(pid);
                }
                Some(Ok(decode::Record::Mmap(mmap)))
                    if !executed.contains(&mmap.pid) && !perf::is_vdso(&mmap) =>
                {
                    if let Some((file, bias)) = crate::backend::identify_mmap(&mmap) {
                        let path = PathBuf::from(String::from_utf8_lossy(mmap.path).into_owned());
                        let image = self.image(path, &file, mmap.inode, true);
                        self.found_probes_in(&mmap, image, bias);
                    }
                }
                _ => {}
            }
        }
    }

    pub fn load_stopped(&mut self) {
        self.load_stopped_while(|_| {});
    }

    pub fn load_stopped_while(&mut self, mut tick: impl FnMut(&mut Self)) {
        if let Some(image) = self.reorder.stopped {
            self.complete_image_while(image, &mut tick);
        }
    }

    pub(super) fn register_image(
        &mut self,
        path: &std::path::Path,
        mut source: Option<PendingSource>,
    ) -> usize {
        let began = self.own_cpu();
        let id = ModuleImageId::new(u32::try_from(self.modules.images.len()).unwrap_or(u32::MAX));
        let (build_id, probes, digest, size, bun, failed) = match &source {
            Some(PendingSource::Bytes(data)) => {
                let parsed = crate::debug_info::macho::parse_native_object(data.as_slice()).ok();
                let build_id = parsed
                    .as_ref()
                    .and_then(|file| object::Object::build_id(file).ok().flatten().map(hex));
                let probes = parsed.as_ref().map(probes::table);
                let bun = parsed
                    .as_ref()
                    .is_some_and(crate::debug_info::elf::is_bun_object);
                let digest = twox_hash::XxHash3_128::oneshot(data).to_le_bytes();
                (build_id, probes, digest, data.len() as u64, bun, false)
            }
            Some(PendingSource::File(opened, len)) => {
                crate::debug_info::elf_file::streaming_digest(opened, *len).map_or(
                    (None, None, [0; 16], 0, false, true),
                    |digest| {
                        let cache = crate::debug_info::elf_file::read_cache(opened, *len);
                        if let Some(meta) = crate::debug_info::elf::parse_elf_header_meta(&cache)
                            && !meta.has_probes
                        {
                            let build_id = meta.build_id.as_deref().map(hex);
                            return (
                                build_id,
                                Some(Ok(None)),
                                digest,
                                *len,
                                meta.has_bun_note,
                                false,
                            );
                        }
                        let parsed = crate::debug_info::macho::parse_native_read_ref(&cache).ok();
                        let build_id = parsed.as_ref().and_then(|file| {
                            object::Object::build_id(file).ok().flatten().map(hex)
                        });
                        let probes = parsed.as_ref().map(probes::table);
                        let bun = parsed
                            .as_ref()
                            .is_some_and(crate::debug_info::elf::is_bun_object);
                        (build_id, probes, digest, *len, bun, false)
                    },
                )
            }
            None => (None, None, [0; 16], 0, false, false),
        };
        if failed {
            source = None;
        }
        let module =
            self.sink
                .builder
                .module(&path.to_string_lossy(), build_id.as_deref(), digest, size);

        let probes = match probes {
            Some(Ok(table)) => table.map(Arc::new),
            Some(Err(why)) => {
                let text = format!(
                    "{}: its instrumentation cannot be read: {why}",
                    path.display()
                );
                self.sink.builder.marker(
                    self.reorder.latest.cast_signed(),
                    MarkerKind::Probes,
                    &text,
                );
                None
            }
            None => None,
        };

        let image = self.modules.images.len();
        self.modules.images.push(Image {
            v8: false,
            bun,
            info: None,
            id,
            module,
            probes,
            anonymous: false,
            deferred: None,
            generated: false,
            code_keepers: std::sync::OnceLock::new(),
            v8_builtins_span: std::sync::OnceLock::new(),
            copied: None,
            pending: Some(Pending {
                path: path.to_owned(),
                source,
                digest,
                build_id,
            }),
        });
        self.stats.loading += self.own_cpu().saturating_sub(began);
        image
    }

    pub(super) fn complete_image(&mut self, image: usize) {
        self.complete_image_while(image, &mut |_| {});
    }

    pub(super) fn complete_image_while(&mut self, image: usize, tick: &mut dyn FnMut(&mut Self)) {
        let Some((path, source, digest)) = image_of_mut(&mut self.modules.images, image)
            .pending
            .as_mut()
            .map(|pending| (pending.path.clone(), pending.source.take(), pending.digest))
        else {
            return;
        };

        let began = self.own_cpu();
        let id = image_of(&self.modules.images, image).id;
        #[cfg(debug_assertions)]
        test_hold(&path, "");
        let setup_cpu = self.own_cpu().saturating_sub(began);
        let pool_before = crate::pool::cpu();
        let after_collection = self.modules.debug_loading == DebugLoading::AfterCollection;
        let search = self.modules.search.clone();
        let background_threshold = if self.probes.interpreted.is_some() {
            512 * 1024
        } else {
            4 * 1024 * 1024
        };
        let spawn_background = match &source {
            Some(PendingSource::Bytes(data)) => data.len() > background_threshold,
            Some(PendingSource::File(_, len)) => *len > background_threshold as u64,
            None => false,
        };
        // Keep `pending` present while DWARF parses on a scoped thread so periodic
        // `tick` drains resolve transient Python/V8 heap frames without paying
        // thread-spawn overhead on small startup libraries (`ld-linux`, `libdl`).
        let tick_every = if self.probes.interpreted.is_some() {
            std::time::Duration::from_millis(1)
        } else {
            std::time::Duration::from_millis(5)
        };
        let (loaded, pinned_file, worker_cpu) = if spawn_background {
            std::thread::scope(|scope| {
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                let load_path = &path;
                let search = &search;
                scope.spawn(move || {
                    let _ = tx.send(load_pending_source(
                        source,
                        load_path,
                        digest,
                        id,
                        after_collection,
                        search,
                    ));
                });
                loop {
                    match rx.recv_timeout(tick_every) {
                        Ok(done) => break done,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => tick(self),
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            break (None, None, std::time::Duration::ZERO);
                        }
                    }
                }
            })
        } else {
            load_pending_source(source, &path, digest, id, after_collection, &search)
        };
        let pool_spent = crate::pool::cpu().saturating_sub(pool_before);
        let post_began = self.own_cpu();
        let build_id = image_of_mut(&mut self.modules.images, image)
            .pending
            .take()
            .and_then(|pending| pending.build_id);
        let deferred = loaded.as_ref().is_some_and(|(_, deferred)| *deferred);
        let info = loaded.map(|(info, _)| info);

        if let Some(info) = &info {
            self.record_image_settings(&path, info, deferred);
        }

        let entry = image_of_mut(&mut self.modules.images, image);
        entry.v8 = info
            .as_ref()
            .is_some_and(|info| microscope_lang_node::is_v8(&info.image));
        entry.bun |= info
            .as_ref()
            .is_some_and(|info| microscope_lang_bun::is_bun(&info.image));
        entry.info = info;
        entry.deferred = deferred.then_some(DeferredImage {
            digest,
            build_id,
            file: pinned_file,
        });
        let spent = setup_cpu + worker_cpu + pool_spent + self.own_cpu().saturating_sub(post_began);
        self.stats.loading += spent;
        record!(
            "record: loaded {} in {} ms of CPU",
            path.display(),
            spent.as_millis()
        );
    }

    fn record_image_settings(&mut self, path: &std::path::Path, info: &DebugInfo, deferred: bool) {
        if let Some(unkept) = info.image.unkept_in_cache() {
            self.sink.builder.setting(
                &format!("image cache {}", path.display()),
                &unkept.to_string(),
            );
        }
        if !deferred
            && let crate::DebugInformation::Incomplete { reason } = info.image.debug_information()
            && info.image.locals_left_out().as_deref() != Some(&*reason)
        {
            self.sink.builder.setting(
                &format!("debug information {}", path.display()),
                &format!("incomplete: {reason}"),
            );
        }
        if let Some(reason) = crate::unsupported_v8_layout(&info.image) {
            self.sink.builder.setting(
                &format!("v8 runtime {}", path.display()),
                &format!("unsupported: {reason}"),
            );
        }
        if let Some(reason) = crate::unsupported_python_layout(&info.image) {
            self.sink.builder.setting(
                &format!("python runtime {}", path.display()),
                &format!("unsupported: {reason}"),
            );
        }
        if let Some(bun) = microscope_lang_bun::runtime_from_image(&info.image) {
            let no_debug_info = !bun.has_debug_info
                && !matches!(
                    info.image.debug_information(),
                    crate::DebugInformation::Loaded
                );
            if no_debug_info && let Some(archive) = bun.debug_archive_name() {
                let value = bun
                    .release_tag()
                    .map_or_else(|| archive.clone(), |tag| format!("{archive}|{tag}"));
                self.sink
                    .builder
                    .setting(&format!("bun debug {}", path.display()), &value);
            }
            if bun.aot_code_range.is_some() && !bun.has_aot_symbols {
                self.sink
                    .builder
                    .setting(&format!("bun aot {}", path.display()), "missing-symbols");
            }
            if let Some(reason) = bun.unsupported_reason() {
                self.sink.builder.setting(
                    &format!("bun runtime {}", path.display()),
                    &format!("unsupported: {reason}"),
                );
            }
        }
    }

    pub(super) fn perf_map_module(&mut self, pid: Pid, time: u64, stale: &Stale) {
        let held: &[Mapped] = self
            .modules
            .processes
            .get(&pid)
            .map_or(&[], |process| &process.mapped);
        let carries_v8 = held
            .iter()
            .any(|mapped| image_of(&self.modules.images, mapped.image).v8);
        if carries_v8 {
            let generated: Vec<std::ops::Range<u64>> = held
                .iter()
                .filter(|mapped| {
                    image_of(&self.modules.images, mapped.image).generated
                        && mapped.start < stale.end
                        && stale.start < mapped.end
                })
                .map(|mapped| mapped.start.max(stale.start)..mapped.end.min(stale.end))
                .collect();
            for code in generated {
                self.generated_module(pid, time, stale.range, code, &stale.functions);
                let held = self.modules.processes.entry(pid).or_default().mapped.edit();
                if let Some(named) = held.pop() {
                    held.insert(0, named);
                }
            }
            return;
        }

        let began = self.own_cpu();
        let id = ModuleImageId::new(u32::try_from(self.modules.images.len()).unwrap_or(u32::MAX));
        let range = crate::AddressRange {
            start: ImageAddress::new(stale.start),
            end: ImageAddress::new(stale.end),
        };
        let mut digest = twox_hash::XxHash3_128::new();
        digest.write(&stale.start.to_le_bytes());

        for function in &stale.functions {
            digest.write(&function.entry.start.to_le_bytes());
            digest.write(&function.entry.end.to_le_bytes());
            digest.write(function.entry.name.as_bytes());
        }

        let is_jsc = self
            .modules
            .processes
            .get(&pid)
            .is_some_and(|process| process.is_jsc);
        let target = self.process_target(pid);
        let info = crate::debug_info::perf_map::load_with_options_for(
            std::path::Path::new(&stale.path),
            id,
            range,
            &stale.functions,
            &stale.lines,
            is_jsc || stale.from_jitdump,
            target,
        )
        .ok();
        let code = stale.start..stale.end;
        self.anonymous_module(
            pid,
            time,
            (id, &stale.path, digest.finish_128()),
            code,
            info,
        );
        self.stats.loading += self.own_cpu().saturating_sub(began);
    }

    pub(super) fn jit_object_module(&mut self, pid: Pid, time: u64, object: &JitCode) {
        let began = self.own_cpu();
        let id = ModuleImageId::new(u32::try_from(self.modules.images.len()).unwrap_or(u32::MAX));
        let info = crate::debug_info::load_transient_bytes(
            std::path::Path::new(&object.path),
            &object.bytes,
            id,
        )
        .ok();
        let digest = twox_hash::XxHash3_128::oneshot(&object.bytes);
        let code = object.start..object.end;
        self.anonymous_module(pid, time, (id, &object.path, digest), code, info);
        self.stats.loading += self.own_cpu().saturating_sub(began);
    }

    pub(super) fn jsc_code(&mut self, pid: Pid, time: u64, code: std::ops::Range<u64>) {
        let began = self.own_cpu();
        let id = ModuleImageId::new(u32::try_from(self.modules.images.len()).unwrap_or(u32::MAX));
        let path = format!("[JSC JIT {:#x}]", code.start);
        let bounds = crate::AddressRange {
            start: ImageAddress::new(code.start),
            end: ImageAddress::new(code.end),
        };
        let target = self.process_target(pid);
        let info = crate::debug_info::runtime_code::load_for(
            std::path::Path::new(&path),
            id,
            bounds,
            target,
        )
        .ok();
        let digest = twox_hash::XxHash3_128::oneshot(path.as_bytes());
        self.anonymous_module(pid, time, (id, &path, digest), code, info);
        if let Some(image) = self.modules.images.last_mut() {
            image.generated = true;
        }
        self.stats.loading += self.own_cpu().saturating_sub(began);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "registers V8 embedded/generated code windows and refreshes live process memory views"
    )]
    pub(super) fn v8_code(
        &mut self,
        pid: Pid,
        time: u64,
        code: std::ops::Range<u64>,
        generated: bool,
    ) {
        let Some(process) = self.modules.processes.get(&pid) else {
            return;
        };
        let v8_indices: Vec<(usize, Mapped)> = process
            .mapped
            .iter()
            .enumerate()
            .filter(|(_, mapped)| mapped.loaded.window.is_none())
            .filter(|(_, mapped)| {
                let image = image_of(&self.modules.images, mapped.image);
                image.v8 && image.info.is_some()
            })
            .map(|(index, mapped)| (index, *mapped))
            .collect();
        if v8_indices.is_empty() {
            return;
        }

        let access = self.modules.access_table.access(pid.get());
        let live_mapping = access.mapping_at(code.start);
        let read_only = live_mapping.as_ref().is_ok_and(|mapping| {
            mapping
                .as_ref()
                .is_some_and(|mapping| code.end <= mapping.end && !mapping.writable)
        });
        if read_only && let Some(process) = self.modules.processes.get_mut(&pid) {
            for &(_, mapped) in &v8_indices {
                let image = image_of(&self.modules.images, mapped.image);
                let Some(info) = image.info.as_ref() else {
                    continue;
                };
                let key = (
                    mapped.image,
                    mapped.loaded.load_bias.get(),
                    mapped.start,
                    mapped.end,
                );
                let _ = cached_stored_code(&mut process.stored_code, key, || {
                    access.stored_code_of(
                        image
                            .code_keepers
                            .get_or_init(|| crate::backend::code_keepers(info)),
                        mapped.loaded,
                        mapped.start..mapped.end,
                    )
                });
            }
        }

        let Some(process) = self.modules.processes.get(&pid) else {
            return;
        };
        let v8: Vec<(usize, &Mapped, &Image, &DebugInfo)> = v8_indices
            .iter()
            .filter_map(|&(index, _)| {
                let mapped = process.mapped.get(index)?;
                let image = image_of(&self.modules.images, mapped.image);
                let info = image.info.as_ref().filter(|_| image.v8)?;
                Some((index, mapped, image, info))
            })
            .collect();
        let copy = read_only
            .then(|| {
                let sources: Vec<crate::unwind::code_copies::Source<'_, usize>> = v8
                    .iter()
                    .map(|&(index, mapped, image, info)| {
                        let key = (
                            mapped.image,
                            mapped.loaded.load_bias.get(),
                            mapped.start,
                            mapped.end,
                        );
                        let cached = process.stored_code.get(&key).map_or(&[][..], Vec::as_slice);
                        crate::unwind::code_copies::Source {
                            key: index,
                            image: &info.image,
                            loaded: mapped.loaded,
                            stored: image
                                .copied
                                .into_iter()
                                .chain(cached.iter().copied())
                                .collect(),
                        }
                    })
                    .collect();
                access.copy_of_memory(&code, &sources)
            })
            .flatten()
            .and_then(|proven| {
                let source = process.mapped.get(proven.source)?;
                Some((*source, proven.image_start, proven.length))
            })
            .or_else(|| match_exited_v8_builtin_copy(&access, &code, &live_mapping, &v8));
        drop(v8);

        let Some((source, image_start, length)) = copy else {
            // `generated` is false for file mappings, which cannot hold V8's
            // generated code.
            if generated {
                self.generated_module(pid, time, code.start, code, &[]);
            }
            return;
        };

        image_of_mut(&mut self.modules.images, source.image).copied = Some((
            image_start,
            ImageAddress::new(image_start.get().saturating_add(length)),
        ));
        let end = code.start.saturating_add(length);
        let bias = LoadBias::between(image_start, crate::VirtualAddress::new(code.start));
        let loaded = LoadedModule {
            id: ModuleId::new(self.modules.next_module),
            image: source.loaded.image,
            load_bias: bias,
            window: Some(crate::AddressRange {
                start: image_start,
                end: ImageAddress::new(image_start.get().saturating_add(length)),
            }),
        };
        self.modules.next_module += 1;
        let module = image_of(&self.modules.images, source.image).module;
        let process = self.sink.builder.process(pid, time.cast_signed());
        let held = self.modules.processes.entry(pid).or_default().mapped.edit();
        uncover(held, code.start, end);
        held.insert(
            0,
            Mapped {
                start: code.start,
                end,
                image: source.image,
                loaded,
            },
        );
        self.sink.builder.mapping(Mapping {
            process,
            module,
            start: code.start,
            end,
            file_offset: 0,
            bias: bias.get(),
            time: time.cast_signed(),
        });
    }

    pub(super) fn generated_module(
        &mut self,
        pid: Pid,
        time: u64,
        mapped: u64,
        code: std::ops::Range<u64>,
        jitted: &[crate::debug_info::perf_map::Jitted],
    ) {
        let began = self.own_cpu();
        let id = ModuleImageId::new(u32::try_from(self.modules.images.len()).unwrap_or(u32::MAX));
        let path = format!("[V8 code {mapped:#x}]");
        let bounds = crate::AddressRange {
            start: ImageAddress::new(code.start),
            end: ImageAddress::new(code.end),
        };
        let target = self.process_target(pid);
        let info = crate::debug_info::perf_map::load_runtime_code_for(
            std::path::Path::new(&path),
            id,
            bounds,
            jitted,
            target,
        )
        .ok();
        let mut digest = twox_hash::XxHash3_128::new();
        digest.write(path.as_bytes());

        for function in jitted {
            digest.write(&function.entry.start.to_le_bytes());
            digest.write(&function.entry.end.to_le_bytes());
            digest.write(function.entry.name.as_bytes());
        }

        self.anonymous_module(pid, time, (id, &path, digest.finish_128()), code, info);
        if let Some(image) = self.modules.images.last_mut() {
            image.generated = true;
        }
        self.stats.loading += self.own_cpu().saturating_sub(began);
    }

    fn process_target(&self, pid: Pid) -> crate::TargetDescription {
        self.modules
            .processes
            .get(&pid)
            .and_then(|process| {
                process.mapped.iter().find_map(|mapped| {
                    self.modules
                        .images
                        .get(mapped.image)?
                        .info
                        .as_ref()
                        .map(|info| info.image.target())
                })
            })
            .unwrap_or(crate::TargetDescription::X86_64)
    }

    pub(super) fn anonymous_module(
        &mut self,
        pid: Pid,
        time: u64,
        (id, path, digest): (ModuleImageId, &str, u128),
        code: std::ops::Range<u64>,
        info: Option<DebugInfo>,
    ) {
        let module =
            self.sink
                .builder
                .module(path, None, digest.to_le_bytes(), code.end - code.start);
        let image = self.modules.images.len();
        self.modules.images.push(Image {
            v8: info
                .as_ref()
                .is_some_and(|info| microscope_lang_node::is_v8(&info.image)),
            bun: false,
            info,
            id,
            module,
            probes: None,
            anonymous: true,
            deferred: None,
            generated: false,
            code_keepers: std::sync::OnceLock::new(),
            v8_builtins_span: std::sync::OnceLock::new(),
            copied: None,
            pending: None,
        });

        let loaded = LoadedModule {
            id: ModuleId::new(self.modules.next_module),
            image: id,
            load_bias: LoadBias::new(0),
            window: None,
        };
        self.modules.next_module += 1;
        let process = self.sink.builder.process(pid, time.cast_signed());
        let held = self.modules.processes.entry(pid).or_default().mapped.edit();
        uncover(held, code.start, code.end);
        held.push(Mapped {
            start: code.start,
            end: code.end,
            image,
            loaded,
        });
        self.sink.builder.mapping(Mapping {
            process,
            module,
            start: code.start,
            end: code.end,
            file_offset: 0,
            bias: 0,
            time: time.cast_signed(),
        });
    }

    pub(super) fn refresh_perf_map(
        &mut self,
        sample: &decode::Sample<'_>,
        frames: &[SampledFrame],
        addresses: &mut Vec<u64>,
    ) -> bool {
        addresses.clear();
        addresses.extend(
            frames
                .iter()
                .map(|frame| frame.address.get())
                .chain(self.unwind.chain.first().copied())
                .chain(
                    self.unwind
                        .chain
                        .iter()
                        .skip(1)
                        .map(|address| address.wrapping_sub(1)),
                ),
        );
        let addresses = addresses.as_slice();
        let recovered = self.map_unseen_code(sample, addresses);

        let Some(process) = self.modules.processes.get_mut(&sample.pid) else {
            return recovered;
        };

        let images = &self.modules.images;
        let mapped = &process.mapped;
        let descriptors = || {
            let descriptors: BTreeSet<u64> = mapped
                .iter()
                .filter_map(|mapped| Some((mapped, image_of(images, mapped.image).info.as_ref()?)))
                .flat_map(|(mapped, info)| {
                    info.image
                        .symbols_named(gdb_jit::DESCRIPTOR)
                        .filter_map(|symbol| mapped.loaded.virtual_address(symbol.address()).ok())
                        .map(crate::VirtualAddress::get)
                        .collect::<Vec<_>>()
                })
                .collect();
            descriptors.into_iter().collect()
        };

        let unnamed = addresses.iter().copied().filter(|&address| {
            mapped.piece_at(address).is_none_or(|mapped| {
                let image = image_of(images, mapped.image);
                (image.generated || image.anonymous)
                    && !image.info.as_ref().is_some_and(|info| {
                        info.image.symbolize(ImageAddress::new(address)).is_some()
                    })
            })
        });
        let access = self.modules.access_table.access(sample.pid.get());
        let refreshed = process
            .jit
            .refresh_with_access(&access, sample.time, unnamed, descriptors);
        if let Some(problem) = process.jit.take_problem() {
            self.sink.builder.setting(
                &format!("perf map {}", sample.pid),
                &format!("not read: {problem}"),
            );
        }

        for stale in &refreshed.stale {
            self.perf_map_module(sample.pid, sample.time, stale);
        }

        for object in &refreshed.objects {
            self.jit_object_module(sample.pid, sample.time, object);
        }

        recovered || !refreshed.stale.is_empty() || !refreshed.objects.is_empty()
    }

    pub(super) fn lost(&mut self, time: u64) {
        if self
            .modules
            .lost_mappings
            .back()
            .is_some_and(|(read, _)| time < *read)
        {
            return;
        }

        let read = super::super::session::monotonic();
        let access_table = &self.modules.access_table;
        let mappings = self
            .modules
            .processes
            .keys()
            .filter_map(|&pid| Some((pid, access_table.access(pid.get()).mappings().ok()?)))
            .collect();
        record!("record: a ring lost records at {time}, mappings read at {read}");
        self.modules.lost_mappings.push_back((read, mappings));
    }

    pub(super) fn map_lost_before(&mut self, time: u64) {
        while self
            .modules
            .live_unmapped
            .front()
            .is_some_and(|(read, ..)| *read <= time)
        {
            if let Some((read, pid, addresses)) = self.modules.live_unmapped.pop_front() {
                self.map_unseen_code_of(pid, read, &addresses);
            }
        }

        while let Some((read, _)) = self.modules.lost_mappings.front()
            && *read <= time
        {
            let Some((read, processes)) = self.modules.lost_mappings.pop_front() else {
                break;
            };

            for (pid, mappings) in processes {
                for mapping in &mappings {
                    let mmap = decode::Mmap {
                        pid,
                        start: mapping.start,
                        length: mapping.end - mapping.start,
                        file_offset: mapping.file_offset,
                        inode: Some(mapping.inode),
                        executable: mapping.executable,
                        path: &mapping.path,
                        time: read,
                    };

                    if !self.holds(&mmap) && crate::backend::identify_mmap(&mmap).is_some() {
                        record!(
                            "record: mapped {} at {:#x} after a loss",
                            String::from_utf8_lossy(mmap.path),
                            mmap.start
                        );
                        self.mmap(&mmap);
                    }
                }
            }
        }
    }

    pub(super) fn holds(&self, mmap: &decode::Mmap<'_>) -> bool {
        let key = (
            PathBuf::from(String::from_utf8_lossy(mmap.path).into_owned()),
            mmap.inode.unwrap_or(0),
        );
        let end = mmap.start.saturating_add(mmap.length);
        let (Some(&image), Some(process)) = (
            self.modules.image_index.get(&key),
            self.modules.processes.get(&mmap.pid),
        ) else {
            return false;
        };

        process
            .mapped
            .iter()
            .any(|mapped| mapped.image == image && mapped.start <= mmap.start && end <= mapped.end)
    }

    pub(super) fn map_unseen_code(
        &mut self,
        sample: &decode::Sample<'_>,
        addresses: &[u64],
    ) -> bool {
        self.map_unseen_code_of(sample.pid, sample.time, addresses)
    }

    pub fn map_live_code(&mut self, pid: Pid, time: u64, addresses: &[u64]) {
        if !addresses.is_empty() {
            self.modules
                .live_unmapped
                .push_back((time, pid, addresses.to_vec()));
        }
    }

    pub(super) fn map_unseen_code_of(&mut self, pid: Pid, time: u64, addresses: &[u64]) -> bool {
        let Some(process) = self.modules.processes.get(&pid) else {
            return false;
        };

        let unseen: Vec<u64> = addresses
            .iter()
            .copied()
            .filter(|&address| {
                process.mapped.piece_at(address).is_none() && process.jit.unseen(address, time)
            })
            .collect();
        if unseen.is_empty() {
            return false;
        }

        let Ok(mut mappings) = self
            .modules
            .access_table
            .access(pid.get())
            .mappings_at(&unseen)
        else {
            return false;
        };
        mappings.sort_by_key(|mapping| mapping.start);

        let mut mapped = false;
        for mapping in &mappings {
            let mmap = decode::Mmap {
                pid,
                start: mapping.start,
                length: mapping.end - mapping.start,
                file_offset: mapping.file_offset,
                inode: Some(mapping.inode),
                executable: mapping.executable,
                path: &mapping.path,
                time,
            };
            if perf::is_anonymous_code(&mmap) {
                self.mmap(&mmap);
                mapped = true;
            }
        }

        mapped
    }
}
