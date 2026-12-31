use std::collections::BTreeMap;
use std::sync::{LazyLock, Mutex, PoisonError};

use foldhash::HashMap;

use super::super::frame_pointers::{CallSites, call_sites};
use super::super::interpreted::{self};
use super::super::tasks::{Snapshot, WaitFrame};
use crate::capture::builder::LineInput;
use crate::capture::records::{
    AccountKind, FrameKind, GapReason, MarkerKind, NONE, Zone, role_number,
};
use crate::profiler::perf_types as perf;

use crate::debug_info::DebugInfo;
use crate::model::{Pid, Tid};
use crate::{ImageAddress, LoadBias, LoadedModule};

use super::state::{DeferredImage, LOCATED_KEPT, Located, Mapped, Sites};
use super::{Processor, READ_DRAINS, READ_SLACK, image_of, line_input, modules_in, symbolize};

type CachedCallSites = (CallSites, bool, Option<String>);

const MAX_CALL_SITE_CACHE_ENTRIES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct BinaryIdentity {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
}

impl BinaryIdentity {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt as _;
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
        }
    }
}

#[derive(Default)]
struct CallSiteCache {
    entries: BTreeMap<BinaryIdentity, (u64, CachedCallSites)>,
    seq: u64,
    #[cfg(test)]
    hits: u64,
    #[cfg(test)]
    misses: u64,
}

impl CallSiteCache {
    fn get(&mut self, key: BinaryIdentity) -> Option<CachedCallSites> {
        let entry = self.entries.get_mut(&key)?;
        self.seq = self.seq.saturating_add(1);
        entry.0 = self.seq;
        #[cfg(test)]
        {
            self.hits = self.hits.saturating_add(1);
        }
        Some(entry.1.clone())
    }

    fn insert(&mut self, key: BinaryIdentity, value: CachedCallSites) {
        #[cfg(test)]
        {
            self.misses = self.misses.saturating_add(1);
        }
        self.seq = self.seq.saturating_add(1);
        if !self.entries.contains_key(&key)
            && self.entries.len() >= MAX_CALL_SITE_CACHE_ENTRIES
            && let Some((&oldest_key, _)) = self.entries.iter().min_by_key(|(_, (s, _))| *s)
        {
            self.entries.remove(&oldest_key);
        }
        self.entries.insert(key, (self.seq, value));
    }
}

static CALL_SITE_CACHE: LazyLock<Mutex<CallSiteCache>> = LazyLock::new(Mutex::default);

fn is_dynamically_linked<'data, R: object::ReadRef<'data>>(file: &object::File<'data, R>) -> bool {
    object::Object::section_by_name(file, ".interp").is_some()
        || object::Object::imports(file).is_ok_and(|imports| !imports.is_empty())
}

impl Processor {
    pub fn call_sites_for_process(
        &mut self,
        path: &std::path::Path,
        pid: Option<u32>,
    ) -> Option<Sites> {
        let _span = crate::span!("record call sites");
        if pid.is_none() {
            let data = object::ReadCache::new(std::fs::File::open(path).ok()?);
            let file = crate::debug_info::macho::parse_native_read_ref(&data).ok()?;
            if is_dynamically_linked(&file) {
                return Some(Sites::Dynamic);
            }
        }

        let (mut combined, dynamic, first_missing) = self.scan_object_call_sites(path)?;
        if !combined.keep_the_chain() {
            return Some(Sites::Static(combined, first_missing));
        }
        if !dynamic {
            return Some(Sites::Static(combined, None));
        }

        let pid = pid?;

        let canonical_main = std::fs::canonicalize(path).ok();
        let libs = crate::backend::mapped_executable_paths(pid);
        if libs.is_empty() {
            return Some(Sites::Dynamic);
        }

        for lib in libs {
            if canonical_main.as_ref().is_some_and(|main| main == &lib) {
                continue;
            }
            let Some((sites, _, missing)) = self.scan_object_call_sites(&lib) else {
                return Some(Sites::Dynamic);
            };
            combined.kept = combined.kept.saturating_add(sites.kept);
            combined.not_kept = combined.not_kept.saturating_add(sites.not_kept);
            if !sites.keep_the_chain() {
                return Some(Sites::Static(combined, missing));
            }
        }

        Some(Sites::Static(combined, None))
    }

    pub(super) fn scan_object_call_sites(
        &mut self,
        path: &std::path::Path,
    ) -> Option<CachedCallSites> {
        let meta = std::fs::metadata(path).ok()?;
        let key = BinaryIdentity::from_metadata(&meta);
        let cached = CALL_SITE_CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key);
        if let Some(cached) = cached {
            return Some(cached);
        }

        let data = object::ReadCache::new(std::fs::File::open(path).ok()?);
        let file = crate::debug_info::macho::parse_native_read_ref(&data).ok()?;
        let dynamic = is_dynamically_linked(&file);

        let image = self.image(path.to_owned(), path, Some(key.ino), false);
        let info = image_of(&self.modules.images, image).info.as_ref()?;
        let sites = call_sites(&file, &info.image, info.unwind.as_ref());
        let function = sites.first_not_kept.and_then(|address| {
            info.image
                .symbols()
                .take_while(|symbol| symbol.address().get() <= address)
                .last()
                .map(|symbol| {
                    crate::demangle::qualified_name(symbol.name())
                        .unwrap_or_else(|| symbol.name().to_owned())
                })
        });
        let result = (sites, dynamic, function);
        CALL_SITE_CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, result.clone());
        Some(result)
    }

    pub fn warm_early_runtime(&mut self, path: &std::path::Path) {
        use std::os::unix::fs::MetadataExt;
        if let Some(interpreted) = self.probes.interpreted.as_mut()
            && let Ok(meta) = std::fs::metadata(path)
        {
            interpreted.warm_early(path, meta.ino());
        }
    }

    pub fn program_v8_layout(
        &mut self,
        path: &std::path::Path,
    ) -> Option<crate::process_atlas::sampler_wire::RawV8Layout> {
        use std::os::unix::fs::MetadataExt;
        let inode = std::fs::metadata(path).ok()?.ino();
        let image = self.image(path.to_owned(), path, Some(inode), false);
        interpreted::v8_layout_before(image_of(&self.modules.images, image).info.as_ref()?)
    }

    pub fn program_go_layout(
        &mut self,
        path: &std::path::Path,
        bias: Option<LoadBias>,
    ) -> Option<crate::process_atlas::sampler_wire::RawGoLayout> {
        use std::os::unix::fs::MetadataExt;
        let inode = std::fs::metadata(path).ok()?.ino();
        let image = self.image(path.to_owned(), path, Some(inode), false);
        let info = image_of(&self.modules.images, image).info.as_ref()?;
        interpreted::go_layout_before(info, bias)
    }

    pub(super) fn note_task(
        &mut self,
        pid: Pid,
        thread: u32,
        time: i64,
        leaf: &crate::unwind::sample::SampledFrame,
        owners: &[Mapped],
    ) {
        if self.tasks.tasks_of != Some(pid) {
            return;
        }

        let Some(owner) = leaf.module.and_then(|module| owners.get(module)) else {
            return;
        };

        let address = owner.loaded.load_bias.wrapping_unload(leaf.address);
        let register = image_of(&self.modules.images, owner.image)
            .info
            .as_ref()
            .and_then(|info| info.unwind.task_register(address));
        let value = register.and_then(|register| {
            self.unwind
                .registers
                .iter()
                .find_map(|(number, value)| (*number == register).then_some(*value))
        });
        if let Some(object) = value {
            self.tasks.unclaimed.push((thread, time, object));
        }
    }

    pub fn task_snapshot(
        &mut self,
        pid: Pid,
        (start, end): (u64, u64),
        weight: u64,
        snapshot: &Snapshot,
    ) {
        self.gap(start, end, GapReason::TaskSnapshot);
        self.sink
            .builder
            .count(AccountKind::SnapshotPause as u32, end.saturating_sub(start));
        self.tasks(pid, (start, end), weight, snapshot);
    }

    pub fn live_task_snapshot(
        &mut self,
        pid: Pid,
        (start, end): (u64, u64),
        weight: u64,
        snapshot: &Snapshot,
    ) {
        self.sink
            .builder
            .count(AccountKind::LiveSnapshots as u32, 1);
        self.sink
            .builder
            .count(AccountKind::SnapshotChanged as u32, snapshot.changed);
        let read = u64::try_from(snapshot.waiting.len()).unwrap_or(u64::MAX);
        self.sink.builder.count(
            AccountKind::LiveRead as u32,
            read.saturating_add(snapshot.changed),
        );
        if !snapshot.changed_threads.is_empty() {
            let threads = snapshot
                .changed_threads
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            self.snapshot_noted(start, &format!("threads changed while read: {threads}"));
        }
        self.tasks(pid, (start, end), weight, snapshot);
    }

    pub(super) fn tasks(
        &mut self,
        pid: Pid,
        (start, end): (u64, u64),
        weight: u64,
        snapshot: &Snapshot,
    ) {
        self.sink.builder.count(AccountKind::Snapshots as u32, 1);
        for note in &snapshot.notes {
            self.snapshot_noted(start, note);
        }

        if let Some(first) = snapshot.problems.first() {
            let more = snapshot.problems.len() - 1;
            let text = match more {
                0 => first.clone(),
                _ => format!("{first}, and {more} more"),
            };

            self.snapshot_failed(start, &text);
            let more = u64::try_from(more).unwrap_or(u64::MAX);
            self.sink
                .builder
                .count(AccountKind::SnapshotFailures as u32, more);
        }

        let time = start.cast_signed();
        self.claim(pid, (time, end.cast_signed()), snapshot);

        let since = time.saturating_sub(weight.cast_signed());
        for (tid, labels) in &snapshot.thread_labels {
            let thread = self.thread(pid, Tid::new(*tid), time);
            for (key, value) in labels {
                let site =
                    self.sink
                        .builder
                        .site(key, "", 0, NONE, microscope_probes::abi::SITE_LABEL);
                let value = self.sink.builder.string(value);
                self.sink.builder.zone(
                    thread,
                    Zone {
                        start: since,
                        end: time,
                        site,
                        flags: 0,
                        value,
                    },
                );
            }
        }

        for task in &snapshot.waiting {
            self.unwind.frames.clear();

            for frame in &task.frames {
                let id = match frame {
                    WaitFrame::Code { address, role } => self.code_frame(pid, *address, *role),
                    WaitFrame::Awaited(text) => self.sink.builder.awaited(text),
                    WaitFrame::Interpreted(frame) => self.sink.builder.interpreted(&frame.place()),
                    WaitFrame::Truncated(reason) => self.sink.builder.truncation(*reason, NONE),
                };

                self.unwind.frames.push(id);
            }

            let stack = self.sink.builder.stack(&self.unwind.frames);
            let row = self.sink.builder.task(task.noun, task.number, time);
            if task.labels.is_some() {
                self.sink
                    .builder
                    .describe_task(row, NONE, task.labels.as_deref());
            }

            self.sink
                .builder
                .task_wait(row, time, weight, stack, &task.state);
        }
    }

    pub(super) fn claim(&mut self, pid: Pid, (start, end): (i64, i64), snapshot: &Snapshot) {
        let mut tasks = HashMap::default();

        for task in &snapshot.located {
            let row = self.sink.builder.task(task.noun, task.number, start);
            if task.labels.is_some() {
                self.sink
                    .builder
                    .describe_task(row, NONE, task.labels.as_deref());
            }

            tasks.insert(task.object, row);
        }

        if self.tasks.located.len() == LOCATED_KEPT {
            self.tasks.located.pop_front();
        }

        self.tasks.located.push_back(Located { start, end, tasks });
        self.tasks.tasks_of = Some(pid);
        let mut claimed = 0;
        let mut waiting = Vec::new();

        for (thread, at, object) in std::mem::take(&mut self.tasks.unclaimed) {
            if at >= start {
                waiting.push((thread, at, object));
                continue;
            }

            let before = self
                .tasks
                .located
                .iter()
                .rev()
                .find(|located| located.end <= at);
            let after = self.tasks.located.iter().find(|located| located.start > at);
            if let (Some(before), Some(after)) = (before, after)
                && let Some(&task) = before.tasks.get(&object)
                && after.tasks.get(&object) == Some(&task)
            {
                claimed += self.sink.builder.claim(thread, at, task);
            }
        }

        self.tasks.unclaimed = waiting;
        self.sink
            .builder
            .count(AccountKind::TaskSamples as u32, claimed);
    }

    pub fn code_for_read(
        &mut self,
        pid: Pid,
        watermark: impl Fn() -> u64,
        mut drain: impl FnMut(&mut perf::Blocks),
    ) -> Vec<super::super::tasks::MappedCode> {
        for _ in 0..READ_DRAINS {
            let watermark = watermark();
            if self.reorder.processed_to.saturating_add(READ_SLACK) >= watermark {
                break;
            }
            self.ingest_drained(&mut drain, Some(watermark));
        }
        self.mapped_code(pid)
    }

    pub fn mapped_code(&self, pid: Pid) -> Vec<super::super::tasks::MappedCode> {
        self.modules
            .processes
            .get(&pid)
            .map_or_else(Vec::new, |process| {
                process
                    .mapped
                    .iter()
                    .map(|mapped| super::super::tasks::MappedCode {
                        start: mapped.start,
                        end: mapped.end,
                        image: mapped.loaded.image,
                        bias: mapped.loaded.load_bias,
                        generated: self
                            .modules
                            .images
                            .get(mapped.image)
                            .is_some_and(|image| image.generated),
                    })
                    .collect()
            })
    }

    pub fn modules_of(&self, pid: Pid) -> Vec<(LoadedModule, DebugInfo)> {
        self.modules
            .processes
            .get(&pid)
            .map_or_else(Vec::new, |process| {
                modules_in(process, &self.modules.images)
            })
    }

    pub fn snapshot_noted(&mut self, time: u64, why: &str) {
        record!("record: {why}");
        self.sink
            .builder
            .marker(time.cast_signed(), MarkerKind::TaskSnapshot, why);
    }

    pub fn snapshot_failed(&mut self, time: u64, why: &str) {
        record!("record: {why}");
        self.sink
            .builder
            .count(AccountKind::SnapshotFailures as u32, 1);
        self.sink
            .builder
            .marker(time.cast_signed(), MarkerKind::TaskSnapshot, why);
    }

    pub(super) fn code_frame(&mut self, pid: Pid, address: u64, role: u8) -> u32 {
        let owner = self.modules.processes.get(&pid).and_then(|process| {
            process
                .mapped
                .iter()
                .find(|mapped| mapped.start <= address && address < mapped.end)
                .copied()
        });
        let owner = owner.filter(|owner| self.names(owner, address));
        let (module, address, role) = owner.map_or((NONE, address, role), |owner| {
            (
                image_of(&self.modules.images, owner.image).module,
                owner
                    .loaded
                    .load_bias
                    .wrapping_unload(crate::VirtualAddress::new(address))
                    .get(),
                role,
            )
        });
        self.sink
            .builder
            .frame(FrameKind::Native, module, address, role)
    }

    pub(super) fn names(&self, owner: &Mapped, address: u64) -> bool {
        let image = image_of(&self.modules.images, owner.image);
        !image.anonymous
            || image
                .info
                .as_ref()
                .is_some_and(|info| info.image.symbolize(ImageAddress::new(address)).is_some())
    }

    #[allow(
        clippy::too_many_lines,
        reason = "deferred symbolization coordinates image open, AOT promotion, and per-frame line backfill in one pass"
    )]
    pub(super) fn enrich(&mut self) {
        if !self
            .modules
            .images
            .iter()
            .any(|image| image.deferred.is_some())
        {
            return;
        }
        let _span = crate::span!("record enrich");
        let began = self.own_cpu();

        // Group unsymbolized native frames by module so each deferred module
        // parses only the DWARF CUs covering its sampled PCs.
        let mut module_frames: BTreeMap<u32, Vec<(u32, u64)>> = BTreeMap::new();
        for (index, frame) in self.sink.builder.frames().iter().enumerate() {
            if frame.kind != FrameKind::Native as u8 || frame.module == NONE {
                continue;
            }
            let Ok(frame_id) = u32::try_from(index) else {
                break;
            };
            if self.sink.builder.symbolized(frame_id) {
                continue;
            }
            module_frames
                .entry(frame.module)
                .or_default()
                .push((frame_id, frame.address));
        }

        for image in &mut self.modules.images {
            let Some(DeferredImage {
                digest,
                build_id,
                file,
            }) = image.deferred.take()
            else {
                continue;
            };
            let Some(frames) = module_frames.get(&image.module) else {
                continue;
            };
            let Some(info) = &image.info else { continue };
            let path = info.image.path().to_string_lossy().into_owned();
            let pcs: Vec<ImageAddress> = frames
                .iter()
                .map(|&(_, addr)| ImageAddress::new(addr))
                .collect();
            let result = file.map_or_else(
                || {
                    super::super::symbols::symbolize_located(
                        &path,
                        build_id.as_deref(),
                        digest,
                        &pcs,
                        Some(&info.image),
                        &self.modules.search,
                    )
                    .map(|(_, symbolized)| symbolized)
                },
                |(opened, len)| {
                    crate::debug_info::symbolize_module_file(
                        info.image.path(),
                        &opened,
                        len,
                        digest,
                        &pcs,
                        Some(&info.image),
                        &self.modules.search,
                    )
                    .map_err(|error| error.to_string())
                },
            );
            match result {
                Ok(symbolized) => {
                    if let Some(reason) = symbolized.incomplete {
                        self.sink.builder.setting(
                            &format!("debug information {path}"),
                            &format!("incomplete: {reason}"),
                        );
                    }
                    super::super::symbols::record_symbol_aliases(
                        &mut self.sink.builder,
                        &path,
                        build_id.as_deref(),
                        &symbolized.aliases,
                    );
                    let bun_aot_range = image
                        .bun
                        .then(|| microscope_lang_bun::runtime_from_image(&info.image))
                        .flatten()
                        .and_then(|bun| bun.aot_code_range);
                    for &(frame_id, address) in frames {
                        let Some(lines) = symbolized.lines.get(&ImageAddress::new(address)) else {
                            continue;
                        };
                        if lines.is_empty() {
                            continue;
                        }
                        if lines.len() == 1
                            && let Some(first) = lines.first()
                            && bun_aot_range.is_some_and(|range| {
                                address >= range.start.get() && address < range.end.get()
                            })
                            && let Some(aot) =
                                microscope_lang_bun::parse_aot_symbol(first.function())
                        {
                            self.sink.builder.promote_to_interpreted(
                                frame_id,
                                &crate::capture::builder::InterpretedPlace {
                                    function: aot.function,
                                    file: Some(aot.file),
                                    line: aot.line,
                                    declared: None,
                                },
                            );
                            continue;
                        }
                        let inputs: Vec<LineInput<'_>> = lines.iter().map(line_input).collect();
                        self.sink.builder.symbolize(frame_id, image.module, &inputs);
                    }
                }
                Err(why) => self.sink.builder.setting(
                    &format!("debug information {path}"),
                    &format!("final metadata unavailable: {why}; keeping collection symbols"),
                ),
            }
        }
        let used = self.own_cpu().saturating_sub(began);
        self.stats.loading += used;
        self.sink.builder.setting(
            "final debug enrichment cpu ns",
            &used.as_nanos().to_string(),
        );
    }

    /// Drains any `jitdump` / `perf-<pid>.map` records flushed at process exit
    /// (for example buffered `FILE*` writes in JSC/Bun) and symbolizes any
    /// remaining unsymbolized native frames that fall inside JIT functions.
    pub(super) fn symbolize_jit_late(&mut self) {
        for (&pid, process) in &mut self.modules.processes {
            if process.jit.has_state() {
                process.jit.drain_after_exit(pid.get());
            }
        }
        for (pid, jit) in &mut self.modules.exited_jit {
            jit.drain_after_exit(pid.get());
        }

        let frames: Vec<(u32, u64)> = self
            .sink
            .builder
            .frames()
            .iter()
            .enumerate()
            .filter_map(|(index, frame)| {
                let idx = u32::try_from(index).ok()?;
                if frame.kind != FrameKind::Native as u8
                    || frame.module != NONE
                    || self.sink.builder.symbolized(idx)
                {
                    return None;
                }
                Some((idx, frame.address))
            })
            .collect();
        if frames.is_empty() {
            return;
        }

        for (frame, address) in frames {
            let mut matched: Option<(&str, Option<(&str, u32)>)> = None;
            let mut ambiguous = false;
            for jit in self
                .modules
                .processes
                .values()
                .map(|process| &process.jit)
                .chain(self.modules.exited_jit.iter().map(|(_, jit)| jit))
            {
                if let Some(hit) = jit.lookup(address) {
                    if let Some((prev_name, _)) = matched {
                        if prev_name != hit.0 {
                            ambiguous = true;
                            break;
                        }
                    } else {
                        matched = Some(hit);
                    }
                }
            }
            if ambiguous {
                continue;
            }
            let Some((function, location)) = matched else {
                continue;
            };
            let (file, line) = match location {
                Some((file, line)) => (Some(file.to_owned()), line),
                None => (None, 0),
            };
            let function = function.to_owned();
            if let Some(parsed) = microscope_lang_bun::parse_jitdump_symbol(&function) {
                self.sink.builder.promote_to_interpreted(
                    frame,
                    &crate::capture::builder::InterpretedPlace {
                        function: parsed.function,
                        file: file.as_deref(),
                        line,
                        declared: None,
                    },
                );
                continue;
            }
            let role = role_number(crate::debug_info::perf_map::role(&function));
            self.sink.builder.symbolize(
                frame,
                NONE,
                &[LineInput {
                    function: &function,
                    file: file.as_deref(),
                    line,
                    column: 0,
                    declared: None,
                    role,
                }],
            );
        }
    }

    pub(super) fn symbolize_new(&mut self) {
        let start = self.start_time().unwrap_or(0);
        self.sink.builder.setting("start", &start.to_string());

        let end = self.reorder.latest.max(self.sink.gaps_end).max(start);
        self.sink.builder.setting("end", &end.to_string());

        let images: BTreeMap<u32, usize> = self
            .modules
            .images
            .iter()
            .enumerate()
            .filter(|(_, image)| {
                image.anonymous || (!self.modules.symbols_later && image.deferred.is_none())
            })
            .map(|(index, image)| (image.module, index))
            .collect();
        if images.is_empty() {
            return;
        }

        let _span = crate::span!("record symbolize");
        let frames: Vec<(u32, u32, u64)> = self
            .sink
            .builder
            .frames()
            .iter()
            .enumerate()
            .filter(|(index, frame)| {
                frame.kind == FrameKind::Native as u8
                    && frame.module != NONE
                    && !self
                        .sink
                        .builder
                        .symbolized(u32::try_from(*index).unwrap_or(u32::MAX))
            })
            .map(|(index, frame)| {
                (
                    u32::try_from(index).unwrap_or(u32::MAX),
                    frame.module,
                    frame.address,
                )
            })
            .collect();

        for (frame, module, address) in frames {
            let Some(&image_index) = images.get(&module) else {
                continue;
            };
            let image = image_of(&self.modules.images, image_index);
            let Some(info) = image.info.as_ref() else {
                continue;
            };

            let lines = symbolize(&info.image, ImageAddress::new(address));
            if let Some(alias) = info.image.code_aliases_at(ImageAddress::new(address)) {
                let path = info.image.path().to_string_lossy().into_owned();
                let build_id = self.sink.builder.module_build_id(module).map(str::to_owned);
                super::super::symbols::record_symbol_aliases(
                    &mut self.sink.builder,
                    &path,
                    build_id.as_deref(),
                    &[alias],
                );
            }
            if lines.len() == 1
                && let Some(first) = lines.first()
            {
                if image.bun
                    && let Some(bun) = microscope_lang_bun::runtime_from_image(&info.image)
                    && bun.aot_code_range.is_some_and(|range| {
                        address >= range.start.get() && address < range.end.get()
                    })
                    && let Some(aot) = microscope_lang_bun::parse_aot_symbol(first.function())
                {
                    self.sink.builder.promote_to_interpreted(
                        frame,
                        &crate::capture::builder::InterpretedPlace {
                            function: aot.function,
                            file: Some(aot.file),
                            line: aot.line,
                            declared: None,
                        },
                    );
                    continue;
                }
                if image.anonymous
                    && let Some(parsed) =
                        microscope_lang_bun::parse_jitdump_symbol(first.function())
                {
                    self.sink.builder.promote_to_interpreted(
                        frame,
                        &crate::capture::builder::InterpretedPlace {
                            function: parsed.function,
                            file: first.file(),
                            line: first.line(),
                            declared: None,
                        },
                    );
                    continue;
                }
            }
            let inputs: Vec<LineInput<'_>> = lines.iter().map(line_input).collect();
            self.sink.builder.symbolize(frame, module, &inputs);
        }
    }
}

#[cfg(test)]
mod call_site_cache_tests {
    use super::*;
    use crate::debug_info::DebugFileSearch;

    fn write_tiny_native_object(path: &std::path::Path) {
        use object::write::{Object as WriteObject, StandardSection, Symbol, SymbolSection};
        use object::{
            Architecture, BinaryFormat, Endianness, SymbolFlags, SymbolKind, SymbolScope,
        };

        let (format, arch, code): (BinaryFormat, Architecture, &[u8]) = if cfg!(target_os = "macos")
        {
            (
                BinaryFormat::MachO,
                Architecture::Aarch64,
                &[
                    0xfd, 0x7b, 0xbf, 0xa9, 0xfd, 0x03, 0x00, 0x91, 0xfd, 0x7b, 0xc1, 0xa8, 0xc0,
                    0x03, 0x5f, 0xd6,
                ],
            )
        } else {
            (
                BinaryFormat::Elf,
                Architecture::X86_64,
                &[0x55, 0x48, 0x89, 0xe5, 0x5d, 0xc3],
            )
        };
        let mut writer = WriteObject::new(format, arch, Endianness::Little);
        let text = writer.section_id(StandardSection::Text);
        let offset = writer.append_section_data(text, code, 4);
        writer.add_symbol(Symbol {
            name: b"tiny_fn".to_vec(),
            value: offset,
            size: code.len() as u64,
            kind: SymbolKind::Text,
            scope: SymbolScope::Linkage,
            weak: false,
            section: SymbolSection::Section(text),
            flags: SymbolFlags::None,
        });
        std::fs::write(path, writer.write().expect("write tiny object"))
            .expect("write tiny object file");
    }

    #[test]
    fn scan_object_call_sites_caches_across_processors_by_binary_identity() {
        let dir = crate::test_scratch::TempDir::new("call-site-cache");
        let binary = dir.path().join("tiny.o");
        write_tiny_native_object(&binary);
        let meta = std::fs::metadata(&binary).expect("stat tiny binary");
        let key = BinaryIdentity::from_metadata(&meta);

        // Start from a clean state for this binary key.
        {
            let mut cache = CALL_SITE_CACHE
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            cache.entries.remove(&key);
        }

        let (hits_before, misses_before) = {
            let cache = CALL_SITE_CACHE
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            (cache.hits, cache.misses)
        };

        let mut p1 = Processor::new(DebugFileSearch::default(), 64);
        let first = p1
            .scan_object_call_sites(&binary)
            .expect("scan tiny binary");

        let mut p2 = Processor::new(DebugFileSearch::default(), 64);
        let second = p2
            .scan_object_call_sites(&binary)
            .expect("second scan hits cache");

        assert_eq!(first, second);
        let (hits_after, misses_after) = {
            let cache = CALL_SITE_CACHE
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            (cache.hits, cache.misses)
        };
        assert!(
            misses_after > misses_before,
            "first scan must populate cache"
        );
        assert!(
            hits_after > hits_before,
            "second scan across fresh Processor must hit cache"
        );
    }

    #[test]
    fn call_site_cache_evicts_least_recently_used_entry_when_bounded() {
        let mut cache = CallSiteCache::default();
        let make_key = |ino: u64| BinaryIdentity {
            dev: 1,
            ino,
            len: 4096,
            mtime: 100,
            mtime_nsec: 0,
        };
        let val: CachedCallSites = (CallSites::default(), true, None);
        for ino in 0..MAX_CALL_SITE_CACHE_ENTRIES as u64 {
            cache.insert(make_key(ino), val.clone());
        }
        // Touch key 0 so key 1 becomes the least recently used.
        assert!(cache.get(make_key(0)).is_some());
        cache.insert(make_key(9999), val);
        assert_eq!(cache.entries.len(), MAX_CALL_SITE_CACHE_ENTRIES);
        assert!(cache.entries.contains_key(&make_key(0)));
        assert!(!cache.entries.contains_key(&make_key(1)));
        assert!(cache.entries.contains_key(&make_key(9999)));
    }
}
