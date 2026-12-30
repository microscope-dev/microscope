//! Shared per-process interval-indexed module tables, lazy image handles,
//! vDSO/stored-code caches, and sample/live unwinding helpers.
//!
//! Used by both [`crate::profiler::record`] and [`crate::process_atlas::syscall_stacks`].

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use crate::capture::records::Truncation;
use crate::debug_info::{DebugFileSearch, DebugInfo, UnwindInfo};
use crate::process_atlas::{IntervalMapped, OwnedLine, hex, symbolize_lines, uncover};
use crate::target::perf_types;
use crate::unwind::sample::{
    FrameRules, SampledFrame, SampledState, StackEnd, unwind_memory, unwind_sample_into,
};
use crate::unwind::{DwarfRegister, FramePointerRule, MemoryReader, Modules, UnwindModule};
use crate::{
    AddressRange, Architecture, ImageAddress, LoadedModule, ModuleImage, ModuleImageId,
    TargetDescription, TargetOs, VirtualAddress,
};

/// A mapped memory interval backed by a [`LoadedModule`].
pub trait MappedEntry: IntervalMapped {
    fn loaded(&self) -> LoadedModule;
}

/// Content identity of a mapped binary image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageIdentity {
    pub build_id: Option<String>,
    pub digest: [u8; 16],
    pub size: u64,
}

impl ImageIdentity {
    /// Computes the build ID, content digest, and byte length of an in-memory object.
    #[must_use]
    pub fn from_bytes(data: &[u8]) -> Self {
        let build_id = crate::debug_info::macho::parse_native_object(data)
            .ok()
            .and_then(|file| object_build_id(&file));
        Self {
            build_id,
            digest: twox_hash::XxHash3_128::oneshot(data).to_le_bytes(),
            size: data.len() as u64,
        }
    }
}

/// Extracts a hex-encoded build ID from a parsed object file.
#[must_use]
pub fn object_build_id<'data, R: object::ReadRef<'data>>(
    file: &object::File<'data, R>,
) -> Option<String> {
    object::Object::build_id(file).ok().flatten().map(hex)
}

/// Extracts a hex-encoded build ID from an ELF/Mach-O read cache, preferring the
/// fast ELF header parser before falling back to full `object` parsing.
#[must_use]
pub fn read_ref_build_id<'data, R: object::ReadRef<'data>>(cache: R) -> Option<String> {
    if let Some(meta) = crate::debug_info::elf::parse_elf_header_meta(cache) {
        meta.build_id.as_deref().map(hex)
    } else {
        crate::debug_info::macho::parse_native_read_ref(cache)
            .ok()
            .and_then(|obj| object_build_id(&obj))
    }
}

/// Probes ELF section/note headers for Python and Go runtime markers without
/// loading full debug info.
#[must_use]
pub fn header_runtime_flags_of(file: &Path) -> (bool, bool) {
    let Ok((opened, len)) = crate::debug_info::elf_file::open_checked(file) else {
        return (false, false);
    };
    let header_cache = crate::debug_info::elf_file::read_cache(&opened, len);
    crate::debug_info::elf::parse_elf_header_meta(&header_cache).map_or((false, false), |meta| {
        (meta.has_py_runtime, meta.has_gopclntab)
    })
}

/// Path remembered for an image whose DWARF line/inline tables were deferred.
pub struct DeferredImagePath {
    pub path: PathBuf,
}

/// Materialized debug information and metadata for a mapped image.
#[derive(Clone, Default)]
pub struct LoadedImage {
    pub info: Option<Arc<DebugInfo>>,
    pub identity: Option<Arc<ImageIdentity>>,
    pub deferred: Option<Arc<DeferredImagePath>>,
    pub v8: bool,
}

impl LoadedImage {
    #[must_use]
    pub fn new(
        info: Option<Arc<DebugInfo>>,
        identity: Option<Arc<ImageIdentity>>,
        deferred: Option<Arc<DeferredImagePath>>,
    ) -> Self {
        let v8 = info
            .as_deref()
            .is_some_and(|info| microscope_lang_node::is_v8(&info.image));
        Self {
            info,
            identity,
            deferred,
            v8,
        }
    }
}

/// Loads a file-backed image with profile-mode deferred DWARF and system-cache fallback.
#[must_use]
pub fn load_file_image(file: &Path, id: ModuleImageId, search: &DebugFileSearch) -> LoadedImage {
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
    let build_id = read_ref_build_id(&header_cache);
    drop(header_cache);
    let loaded =
        crate::debug_info::load_profile_module_file(file, &opened, len, digest, id, search).ok();
    let deferred = loaded
        .as_ref()
        .is_some_and(|(_, deferred)| *deferred)
        .then(|| {
            Arc::new(DeferredImagePath {
                path: file.to_path_buf(),
            })
        });
    LoadedImage::new(
        loaded.map(|(info, _)| Arc::new(info)),
        Some(Arc::new(ImageIdentity {
            build_id,
            digest,
            size: len,
        })),
        deferred,
    )
}

struct LazyImage {
    path: PathBuf,
    id: ModuleImageId,
    search: DebugFileSearch,
    loaded: OnceLock<LoadedImage>,
    header_runtime: OnceLock<(bool, bool)>,
}

#[derive(Clone)]
enum ImageState {
    Eager(LoadedImage),
    Lazy(Arc<LazyImage>),
}

/// Shared eager-or-lazy handle to a loaded binary image and its cached metadata.
#[derive(Clone)]
pub struct ImageHandle {
    state: ImageState,
    id: ModuleImageId,
    pub code_keepers: Arc<OnceLock<Vec<Arc<dyn crate::runtime_model::RuntimeModel>>>>,
}

impl Default for ImageHandle {
    fn default() -> Self {
        Self::eager(None, None, None)
    }
}

impl ImageHandle {
    #[must_use]
    pub fn eager(
        info: Option<Arc<DebugInfo>>,
        identity: Option<Arc<ImageIdentity>>,
        deferred: Option<Arc<DeferredImagePath>>,
    ) -> Self {
        let id = info
            .as_ref()
            .map_or(ModuleImageId::new(u32::MAX), |info| info.image.id());
        Self {
            state: ImageState::Eager(LoadedImage::new(info, identity, deferred)),
            id,
            code_keepers: Arc::new(OnceLock::new()),
        }
    }

    #[must_use]
    pub fn lazy(path: PathBuf, id: ModuleImageId, search: DebugFileSearch) -> Self {
        Self {
            state: ImageState::Lazy(Arc::new(LazyImage {
                path,
                id,
                search,
                loaded: OnceLock::new(),
                header_runtime: OnceLock::new(),
            })),
            id,
            code_keepers: Arc::new(OnceLock::new()),
        }
    }

    #[must_use]
    pub const fn id(&self) -> ModuleImageId {
        self.id
    }

    #[must_use]
    pub fn is_loaded(&self) -> bool {
        match &self.state {
            ImageState::Eager(_) => true,
            ImageState::Lazy(lazy) => lazy.loaded.get().is_some(),
        }
    }

    fn loaded_if_ready(&self) -> Option<&LoadedImage> {
        match &self.state {
            ImageState::Eager(loaded) => Some(loaded),
            ImageState::Lazy(lazy) => lazy.loaded.get(),
        }
    }

    fn loaded(&self) -> &LoadedImage {
        match &self.state {
            ImageState::Eager(loaded) => loaded,
            ImageState::Lazy(lazy) => lazy
                .loaded
                .get_or_init(|| load_file_image(&lazy.path, lazy.id, &lazy.search)),
        }
    }

    #[must_use]
    pub fn info(&self) -> Option<&Arc<DebugInfo>> {
        self.loaded().info.as_ref()
    }

    #[must_use]
    pub fn info_if_loaded(&self) -> Option<&Arc<DebugInfo>> {
        self.loaded_if_ready()
            .and_then(|loaded| loaded.info.as_ref())
    }

    #[must_use]
    pub fn identity(&self) -> Option<&Arc<ImageIdentity>> {
        self.loaded().identity.as_ref()
    }

    #[must_use]
    pub fn is_v8(&self) -> bool {
        self.loaded().v8
    }

    #[must_use]
    pub fn is_v8_if_loaded(&self) -> bool {
        self.loaded_if_ready().is_some_and(|loaded| loaded.v8)
    }

    #[must_use]
    pub fn header_runtime_flags(&self) -> (bool, bool) {
        match &self.state {
            ImageState::Eager(_) => (false, false),
            ImageState::Lazy(lazy) => *lazy
                .header_runtime
                .get_or_init(|| header_runtime_flags_of(&lazy.path)),
        }
    }

    #[must_use]
    pub fn symbolize_address(
        &self,
        address: ImageAddress,
        search: &DebugFileSearch,
    ) -> Option<Vec<OwnedLine>> {
        let loaded = self.loaded();
        let info = loaded.info.as_deref()?;
        let (Some(deferred), Some(identity)) = (&loaded.deferred, &loaded.identity) else {
            return Some(symbolize_lines(&info.image, address));
        };

        if let Ok((opened, len)) = crate::debug_info::elf_file::open_checked(&deferred.path)
            && len == identity.size
            && let Ok(symbolized) = crate::debug_info::symbolize_module_file(
                &deferred.path,
                &opened,
                len,
                identity.digest,
                &[address],
                Some(&info.image),
                search,
            )
            && let Some(lines) = symbolized.lines.get(&address)
            && !lines.is_empty()
        {
            return Some(lines.clone());
        }
        Some(symbolize_lines(&info.image, address))
    }
}

/// Three-state lazy cache for the host process's vDSO image and link address.
#[derive(Debug, Clone, Default)]
pub enum VdsoCache<T> {
    #[default]
    Unread,
    Loaded(T, u64),
    Unavailable,
}

impl<T: Clone> VdsoCache<T> {
    /// Returns the cached `(image, link_address)` or loads it once from the host vDSO.
    pub fn get_or_load(&mut self, load: impl FnOnce(Vec<u8>) -> Option<T>) -> Option<(T, u64)> {
        match self {
            Self::Loaded(value, link) => return Some((value.clone(), *link)),
            Self::Unavailable => return None,
            Self::Unread => {}
        }

        let loaded = crate::backend::own_vdso().and_then(|(data, link)| Some((load(data)?, link)));
        *self = match &loaded {
            Some((value, link)) => Self::Loaded(value.clone(), *link),
            None => Self::Unavailable,
        };
        loaded
    }
}

/// Caches non-empty image-relative stored-code ranges per process/mapping key.
pub fn cached_stored_code<K: Copy + Eq + std::hash::Hash>(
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

/// Half-open mapped interval index with cached last-hit fast path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    start: u64,
    last: u64,
    owner: usize,
}

/// Interval-indexed snapshot of a process's mapped modules implementing [`Modules`].
pub struct ModuleIndex<M> {
    owners: Vec<M>,
    infos: Vec<(Arc<ModuleImage>, Arc<dyn UnwindInfo>)>,
    spans: Vec<Span>,
    by_start: Option<Vec<Span>>,
    last_span: AtomicUsize,
    last_piece: AtomicUsize,
}

impl<M: std::fmt::Debug> std::fmt::Debug for ModuleIndex<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModuleIndex")
            .field("owners", &self.owners)
            .field("spans", &self.spans)
            .finish_non_exhaustive()
    }
}

impl<M: MappedEntry> ModuleIndex<M> {
    /// Builds an indexed view over `pieces`, filtering to entries whose debug/unwind
    /// info is currently available via `lookup`.
    pub fn new(
        pieces: &[M],
        lookup: impl Fn(&M) -> Option<(Arc<ModuleImage>, Arc<dyn UnwindInfo>)>,
    ) -> Self {
        let (owners, infos): (Vec<M>, Vec<_>) = pieces
            .iter()
            .filter_map(|piece| Some((piece.clone(), lookup(piece)?)))
            .unzip();
        let spans = build_spans(
            owners
                .iter()
                .zip(&infos)
                .map(|(owner, (image, _))| (owner.loaded(), Some(image.address_range()))),
        );

        let mut by_start: Vec<Span> = pieces
            .iter()
            .enumerate()
            .filter(|(_, piece)| piece.start() < piece.end())
            .map(|(owner, piece)| Span {
                start: piece.start(),
                last: piece.end() - 1,
                owner,
            })
            .collect();
        by_start.sort_unstable_by_key(|span| span.start);
        let apart = by_start
            .windows(2)
            .all(|pair| matches!(pair, [a, b] if a.last < b.start));

        Self {
            owners,
            infos,
            spans,
            by_start: apart.then_some(by_start),
            last_span: AtomicUsize::new(0),
            last_piece: AtomicUsize::new(0),
        }
    }

    #[must_use]
    pub fn owners(&self) -> &[M] {
        &self.owners
    }

    #[must_use]
    pub const fn is_disjoint(&self) -> bool {
        self.by_start.is_some()
    }

    #[must_use]
    pub fn piece_at<'a>(&self, pieces: &'a [M], address: u64) -> Option<&'a M> {
        let by_start = self.by_start.as_deref()?;
        let span = span_at(by_start, address, &self.last_piece)?;
        pieces.get(span.owner)
    }

    /// Determines the [`TargetDescription`] for unwinding a sample against these modules.
    #[must_use]
    pub fn target_for_sample(
        &self,
        registers: &[(DwarfRegister, u64)],
        chain: &[u64],
    ) -> TargetDescription {
        if let Some(&(_, pc)) = registers
            .iter()
            .find(|&&(r, _)| r == crate::unwind::aarch64::PC)
        {
            if let Some((idx, _)) = self.module_at(VirtualAddress::new(pc)) {
                let target = self.module(idx).image.target();
                if target.architecture == Architecture::Aarch64 {
                    return target;
                }
            }
            if let Some((img, _)) = self
                .infos
                .iter()
                .find(|(img, _)| img.target().architecture == Architecture::Aarch64)
            {
                return img.target();
            }
            return match crate::backend::HOST_OS {
                TargetOs::Macos => TargetDescription::AARCH64_MACOS,
                TargetOs::Linux => TargetDescription::AARCH64_LINUX,
            };
        }
        if let Some((img, _)) = self.infos.first() {
            return img.target();
        }
        for &addr in chain {
            if let Some((idx, _)) = self.module_at(VirtualAddress::new(addr)) {
                return self.module(idx).image.target();
            }
        }
        if registers
            .iter()
            .any(|&(r, _)| r == crate::unwind::PROGRAM_COUNTER)
        {
            return TargetDescription::X86_64;
        }
        SampleUnwinder::host_target()
    }
}

impl<M: MappedEntry> Modules for ModuleIndex<M> {
    #[expect(
        clippy::indexing_slicing,
        reason = "infos and owners are unzipped from one list, and callers pass an index module_at found"
    )]
    fn module(&self, index: usize) -> UnwindModule<'_> {
        debug_assert!(
            index < self.owners.len(),
            "module {index} of {}",
            self.owners.len()
        );
        let (image, unwind) = &self.infos[index];
        UnwindModule {
            loaded: self.owners[index].loaded(),
            image,
            unwind: unwind.as_ref(),
        }
    }

    fn module_at(&self, address: VirtualAddress) -> Option<(usize, ImageAddress)> {
        let owner = span_at(&self.spans, address.get(), &self.last_span)?.owner;
        let image_address = self.owners.get(owner)?.loaded().load_bias.unload(address);
        debug_assert!(image_address.is_some(), "a span lies below its bias");
        Some((owner, image_address?))
    }
}

/// Per-process interval map of mapped entries with a lazily cached [`ModuleIndex`].
#[derive(Debug, Clone)]
pub struct ProcessImageMap<M> {
    pieces: Vec<M>,
    index: Option<Arc<ModuleIndex<M>>>,
}

impl<M> Default for ProcessImageMap<M> {
    fn default() -> Self {
        Self {
            pieces: Vec::new(),
            index: None,
        }
    }
}

impl<M> std::ops::Deref for ProcessImageMap<M> {
    type Target = [M];

    fn deref(&self) -> &[M] {
        &self.pieces
    }
}

impl<M: MappedEntry> ProcessImageMap<M> {
    /// Returns mutable access to the underlying pieces and invalidates any cached index.
    pub fn edit(&mut self) -> &mut Vec<M> {
        self.index = None;
        &mut self.pieces
    }

    /// Removes `[start, end)` from overlapping pieces and invalidates any cached index.
    pub fn uncover(&mut self, start: u64, end: u64) {
        self.index = None;
        uncover(&mut self.pieces, start, end);
    }

    /// Looks up the piece covering `address`, using the cached sorted span index when present.
    #[must_use]
    pub fn piece_at(&self, address: u64) -> Option<&M> {
        if let Some(index) = self.index.as_ref()
            && index.is_disjoint()
        {
            return index.piece_at(&self.pieces, address);
        }
        self.pieces
            .iter()
            .find(|piece| (piece.start()..piece.end()).contains(&address))
    }

    /// Returns the cached [`ModuleIndex`], building it on demand using `lookup`.
    pub fn index(
        &mut self,
        lookup: impl Fn(&M) -> Option<(Arc<ModuleImage>, Arc<dyn UnwindInfo>)>,
    ) -> Arc<ModuleIndex<M>> {
        let index = self
            .index
            .get_or_insert_with(|| Arc::new(ModuleIndex::new(&self.pieces, lookup)));
        Arc::clone(index)
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn has_disjoint_index(&self) -> bool {
        self.index.as_ref().is_some_and(|index| index.is_disjoint())
    }
}

/// Shared sample and live-memory unwinding engine over [`ModuleIndex`].
pub struct SampleUnwinder;

impl SampleUnwinder {
    /// Default target description for the current host OS.
    #[must_use]
    pub const fn host_target() -> TargetDescription {
        match crate::backend::HOST_OS {
            TargetOs::Macos => TargetDescription::AARCH64_MACOS,
            TargetOs::Linux => TargetDescription::X86_64,
        }
    }

    /// Returns the program counter DWARF register present in `registers`.
    #[must_use]
    pub fn pc_register(registers: &[(DwarfRegister, u64)]) -> DwarfRegister {
        if registers
            .iter()
            .any(|&(r, _)| r == crate::unwind::aarch64::PC)
        {
            crate::unwind::aarch64::PC
        } else {
            crate::unwind::program_counter(Self::host_target().architecture)
        }
    }

    /// Unwinds a sampled state into `frames` using an indexed module table.
    pub fn unwind_into<M: MappedEntry>(
        modules: &ModuleIndex<M>,
        rules: &mut FrameRules,
        sample: SampledState<'_>,
        limit: usize,
        frames: &mut Vec<SampledFrame>,
    ) -> StackEnd {
        let target = modules.target_for_sample(sample.registers, sample.chain);
        unwind_sample_into(modules, target, rules, sample, limit, frames)
    }

    /// Refines `StackCopyExhausted` using the requested vs. captured stack copy sizes.
    #[must_use]
    pub const fn classify_stack_copy_end(
        end: StackEnd,
        copied_bytes: usize,
        asked: u64,
        stack_bytes: u64,
    ) -> StackEnd {
        match end {
            StackEnd::Truncated(Truncation::StackCopyExhausted, module) => {
                // The kernel copies nothing where the registers are not the thread's own: a
                // precise sample tags a user instruction, but can interrupt the kernel after it.
                let reason = if asked == 0 && stack_bytes > 0 {
                    Truncation::NoStack
                } else if asked == perf_types::SHORT_STACK_BYTES as u64 && asked < stack_bytes {
                    Truncation::StackShortened
                } else if (copied_bytes as u64) < asked {
                    Truncation::Unreadable
                } else {
                    Truncation::StackCopyExhausted
                };
                StackEnd::Truncated(reason, module)
            }
            end => end,
        }
    }

    /// Refines `StackCopyExhausted` for frame-pointer/callchain-only samples (`stack.is_empty()`).
    #[must_use]
    pub fn classify_empty_stack_end(
        modules: &impl Modules,
        frames: &[SampledFrame],
        end: StackEnd,
    ) -> StackEnd {
        if !matches!(end, StackEnd::Truncated(Truncation::StackCopyExhausted, _)) {
            return end;
        }
        let Some(frame) = frames.last() else {
            return end;
        };
        let Some(index) = frame.module else {
            return end;
        };
        let module = modules.module(index);
        let Ok(address) = module.loaded.image_address(frame.address) else {
            return end;
        };
        match module.unwind.frame_pointer_rule(address) {
            FramePointerRule::NotKept => {
                StackEnd::Truncated(Truncation::FramePointerNotKept, Some(index))
            }
            FramePointerRule::Kept => StackEnd::Truncated(Truncation::ChainEnded, Some(index)),
            FramePointerRule::NoUnwindInfo => {
                StackEnd::Truncated(Truncation::NoUnwindInfo, Some(index))
            }
            FramePointerRule::Outermost => StackEnd::Complete,
        }
    }

    /// Unwinds a sample over lazily loaded module pieces, retrying whenever an
    /// unmapped terminal frame triggers loading a previously unloaded image.
    pub fn unwind_lazy_sample<M: MappedEntry>(
        pieces: &[M],
        lookup: impl Fn(&M) -> Option<(Arc<ModuleImage>, Arc<dyn UnwindInfo>)>,
        mut ensure_loaded: impl FnMut(&[M], u64) -> bool,
        rules: &mut FrameRules,
        sample: SampledState<'_>,
        limit: usize,
    ) -> (Vec<SampledFrame>, StackEnd) {
        let pc_reg = Self::pc_register(sample.registers);
        if let Some(&(_, pc)) = sample.registers.iter().find(|&&(r, _)| r == pc_reg) {
            let _ = ensure_loaded(pieces, pc);
        }
        for &addr in sample.chain {
            let _ = ensure_loaded(pieces, addr);
            let _ = ensure_loaded(pieces, addr.wrapping_sub(1));
        }

        let max_passes = pieces.len().min(64) + 1;
        let mut frames = Vec::new();
        for _ in 0..max_passes {
            let index = ModuleIndex::new(pieces, &lookup);
            let end = Self::unwind_into(&index, rules, sample, limit, &mut frames);
            if let Some(last) = frames.last()
                && last.module.is_none()
                && (ensure_loaded(pieces, last.address.get())
                    || ensure_loaded(pieces, last.address.get().wrapping_sub(1)))
            {
                continue;
            }
            let end = if sample.stack.is_empty() {
                Self::classify_empty_stack_end(&index, &frames, end)
            } else {
                end
            };
            return (frames, end);
        }
        (frames, StackEnd::Complete)
    }

    /// Unwinds live target memory over lazily loaded module pieces, retrying
    /// whenever an unmapped terminal frame triggers loading a new image.
    pub fn unwind_lazy_live<M: MappedEntry>(
        pieces: &[M],
        lookup: impl Fn(&M) -> Option<(Arc<ModuleImage>, Arc<dyn UnwindInfo>)>,
        mut ensure_loaded: impl FnMut(&[M], u64) -> bool,
        target: TargetDescription,
        registers: &[(DwarfRegister, u64)],
        memory: &mut dyn MemoryReader,
        limit: usize,
    ) -> (Vec<SampledFrame>, StackEnd) {
        let max_passes = pieces.len().min(64) + 1;
        for _ in 0..max_passes {
            let index = ModuleIndex::new(pieces, &lookup);
            let (frames, end) = unwind_memory(&index, target, registers, memory, limit);
            if let Some(last) = frames.last()
                && last.module.is_none()
                && (ensure_loaded(pieces, last.address.get())
                    || ensure_loaded(pieces, last.address.get().wrapping_sub(1)))
            {
                continue;
            }
            return (frames, end);
        }
        (Vec::new(), StackEnd::Complete)
    }
}

fn span_at<'a>(spans: &'a [Span], address: u64, last: &AtomicUsize) -> Option<&'a Span> {
    let holds = |span: &&Span| span.start <= address && address <= span.last;
    if let Some(span) = spans.get(last.load(Ordering::Relaxed)).filter(holds) {
        return Some(span);
    }

    let at = spans
        .partition_point(|span| span.start <= address)
        .checked_sub(1)?;
    let span = spans.get(at).filter(holds)?;
    last.store(at, Ordering::Relaxed);
    Some(span)
}

fn build_spans(
    owners: impl Iterator<Item = (LoadedModule, Option<AddressRange<ImageAddress>>)>,
) -> Vec<Span> {
    let mut ranges: Vec<(u128, u128, usize)> = owners
        .enumerate()
        .filter_map(|(owner, (loaded, range))| {
            let mut range = range?;
            if let Some(window) = loaded.window {
                range.start = range.start.max(window.start);
                range.end = range.end.min(window.end);
            }
            let bias = u128::from(loaded.load_bias.get());
            let start = bias + u128::from(range.start.get());
            let end = (bias + u128::from(range.end.get())).min(1 << 64);
            (start < end).then_some((start, end, owner))
        })
        .collect();
    ranges.sort_unstable();

    let mut ends: Vec<u128> = ranges
        .iter()
        .flat_map(|&(start, end, _)| [start, end])
        .collect();
    ends.sort_unstable();
    ends.dedup();

    let mut spans: Vec<Span> = Vec::new();
    let mut open = std::collections::BTreeSet::new();
    let mut closing = std::collections::BinaryHeap::new();
    let mut next = 0;
    for (&start, &end) in ends.iter().zip(ends.iter().skip(1)) {
        while let Some(&(range_start, range_end, owner)) = ranges.get(next)
            && range_start <= start
        {
            open.insert(owner);
            closing.push(std::cmp::Reverse((range_end, owner)));
            next += 1;
        }
        while let Some(&std::cmp::Reverse((range_end, owner))) = closing.peek()
            && range_end <= start
        {
            open.remove(&owner);
            closing.pop();
        }
        let Some(&owner) = open.first() else {
            continue;
        };

        let (Ok(start), Ok(last)) = (u64::try_from(start), u64::try_from(end - 1)) else {
            continue;
        };
        match spans.last_mut() {
            Some(span) if span.owner == owner && span.last.checked_add(1) == Some(start) => {
                span.last = last;
            }
            _ => spans.push(Span { start, last, owner }),
        }
    }

    spans
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::{LoadBias, ModuleId, ModuleImageId};

    #[derive(Debug, Clone, Copy)]
    struct TestPiece {
        start: u64,
        end: u64,
        loaded: LoadedModule,
    }

    impl IntervalMapped for TestPiece {
        fn start(&self) -> u64 {
            self.start
        }
        fn end(&self) -> u64 {
            self.end
        }
        fn set_start(&mut self, start: u64) {
            self.start = start;
        }
        fn set_end(&mut self, end: u64) {
            self.end = end;
        }
    }

    impl MappedEntry for TestPiece {
        fn loaded(&self) -> LoadedModule {
            self.loaded
        }
    }

    fn searched(
        owners: &[(LoadedModule, Option<AddressRange<ImageAddress>>)],
        address: u64,
    ) -> Option<usize> {
        owners.iter().position(|(loaded, range)| {
            range.is_some_and(|range| {
                loaded
                    .load_bias
                    .unload(VirtualAddress::new(address))
                    .is_some_and(|at| loaded.windows(at) && range.contains(at))
            })
        })
    }

    fn owner() -> impl Strategy<Value = (LoadedModule, Option<AddressRange<ImageAddress>>)> {
        let address = prop_oneof![0_u64..64, (u64::MAX - 8)..=u64::MAX];
        let bias = prop_oneof![
            Just(0_u64),
            0_u64..32,
            Just(u64::MAX - 4),
            Just(u64::MAX - 40)
        ];
        let range = (address, 0_u64..48).prop_map(|(start, length)| AddressRange {
            start: ImageAddress::new(start),
            end: ImageAddress::new(start.saturating_add(length)),
        });
        let window = proptest::option::of(range.clone());
        (bias, proptest::option::weighted(0.9, range), window).prop_map(|(bias, range, window)| {
            (
                LoadedModule {
                    id: ModuleId::new(1),
                    image: ModuleImageId::new(1),
                    load_bias: LoadBias::new(bias),
                    window,
                },
                range,
            )
        })
    }

    fn pieces() -> impl Strategy<Value = Vec<TestPiece>> {
        proptest::collection::vec((0_u64..3, 0_u64..4), 0..12)
            .prop_map(|lengths| {
                let mut end = 0;
                lengths
                    .into_iter()
                    .map(|(gap, length)| {
                        let start = end + gap;
                        end = start + length;
                        TestPiece {
                            start,
                            end,
                            loaded: LoadedModule {
                                id: ModuleId::new(1),
                                image: ModuleImageId::new(1),
                                load_bias: LoadBias::new(0),
                                window: None,
                            },
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .prop_shuffle()
    }

    proptest! {
        /// With the index built, a piece is found where a search of the
        /// pieces in order finds it.
        #[test]
        fn the_index_finds_the_piece_a_search_in_order_does(pieces in pieces()) {
            let mut mappings = ProcessImageMap::default();
            mappings.edit().extend_from_slice(&pieces);
            let searched = mappings.clone();
            mappings.index(|_| None);
            prop_assert!(mappings.has_disjoint_index());

            let at = |mappings: &ProcessImageMap<TestPiece>, address| {
                mappings.piece_at(address).map(|piece| (piece.start, piece.end))
            };
            let probes = pieces
                .iter()
                .flat_map(|piece| [piece.start.wrapping_sub(1), piece.start, piece.end.wrapping_sub(1), piece.end])
                .chain([0, u64::MAX]);
            for address in probes {
                prop_assert_eq!(at(&mappings, address), at(&searched, address), "{}", address);
            }
        }

        /// The spans find each address where a search of the modules in
        /// order does: in the first that describes it, or in none. Owners
        /// overlap, wrap, and reach the last address.
        #[test]
        fn spans_find_an_address_where_a_search_in_order_does(
            owners in proptest::collection::vec(owner(), 0..8),
        ) {
            let spans = build_spans(owners.iter().copied());
            let last = AtomicUsize::new(0);
            for pair in spans.windows(2) {
                prop_assert!(pair[0].last < pair[1].start, "{spans:?}");
            }
            let probes = owners
                .iter()
                .flat_map(|(loaded, range)| {
                    let bias = loaded.load_bias.get();
                    let ends = range.iter().chain(&loaded.window).flat_map(|range| {
                        [range.start.get(), range.end.get()]
                    });
                    ends.flat_map(move |end| {
                        let at = end.wrapping_add(bias);
                        [at.wrapping_sub(1), at, at.wrapping_add(1)]
                    })
                })
                .chain([0, 1, 100, u64::MAX - 1, u64::MAX]);
            for address in probes {
                prop_assert_eq!(
                    span_at(&spans, address, &last).map(|span| span.owner),
                    searched(&owners, address),
                    "{:#x} in {:?}",
                    address,
                    spans
                );
            }
        }
    }
}
