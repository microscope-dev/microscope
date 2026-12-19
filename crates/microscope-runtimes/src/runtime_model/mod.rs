//! Language and async runtime models for inspecting managed tasks, stacks,
//! exceptions, dynamic values, and interpreted frames.
//!
//! Each runtime implements [`RuntimeModel`] against two narrow abstractions:
//! [`RuntimeImage`] for static debug info and [`RuntimeStop`] for target
//! memory and thread state at a stop.

mod agents;
mod reader;
mod traits;
mod types;
pub use agents::{
    AgentFailure, AgentRequestTicket, AgentRetirement, AgentRetirementProof, BootstrapTicket,
    PreparedAgentRequest, RuntimeAgent, TargetProcessId,
};
pub use reader::{MemoryStop, StopReader};
pub use traits::{
    AsyncFutureRuntime, InterpretedRuntime, JitCodeRuntime, NativeInspectorRuntime, RuntimeModel,
    StackSwitchingRuntime, TaskRuntime,
};
pub use types::*;

pub mod futures;
mod go;
pub use go::{GoStackLayout, go_stack_layout};
mod records;
pub mod rust;

#[must_use]
pub fn has_exception_hook(image: &microscope_debuginfo::ModuleImage, filter_id: &str) -> bool {
    match filter_id {
        "rust-panic" => rust::has_panic_hook(image),
        _ => true,
    }
}

#[must_use]
pub fn names_runtime_function(name: &str) -> bool {
    ["py:", "js:"].iter().any(|prefix| {
        name.strip_prefix(prefix)
            .is_some_and(|name| !name.starts_with(':'))
    })
}
pub mod thread_ids;
mod tokio;

use std::sync::Arc;

use microscope_core::{
    CoroutineInfo, EntryProvenance, ExceptionFilter, ImageAddress, IntegerValue,
    RecordMemberLayout, ThreadId, TypeInfo, TypeKind, TypeReference, VirtualAddress,
};
use microscope_debuginfo::{ModuleImage, ThreadLocal};

/// Result paired with non-fatal diagnostic gaps encountered while reading
/// target state.
///
/// Runtime queries return partial data rather than failing outright when a
/// single goroutine, shard, or label set is unreadable or mid-mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partial<T> {
    pub value: T,
    pub gaps: Vec<Arc<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrivenFuture {
    pub object: VirtualAddress,
    pub ty: microscope_core::TypeReference,

    pub chain: Vec<futures::AsyncFrame>,

    pub running: Vec<microscope_core::TypeReference>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Member {
    pub offset: u64,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageSymbol {
    pub address: ImageAddress,

    pub size: Option<u64>,
}

/// Static debug-info view of a loaded binary used during runtime detection and
/// layout binding.
///
/// Kept as a narrow trait over [`ModuleImage`] so runtime models stay decoupled
/// from DWARF/ELF internals and can be tested with synthetic images.
pub trait RuntimeImage: std::fmt::Debug {
    fn target(&self) -> microscope_core::TargetDescription {
        microscope_core::TargetDescription::X86_64
    }

    fn producers(&self) -> Vec<&str>;

    fn constant(&self, name: &str) -> Option<IntegerValue>;

    fn symbol(&self, name: &str) -> Option<ImageSymbol>;

    fn functions_starting(&self, prefix: &str) -> Vec<ImageSymbol> {
        let _ = prefix;
        Vec::new()
    }

    fn function_answering(&self, name: &str) -> Option<ImageSymbol>;

    fn symbol_at(&self, address: ImageAddress) -> Option<Arc<str>>;

    fn vtable_class(&self, address: ImageAddress) -> Option<(String, ImageAddress)> {
        let _ = address;
        None
    }

    fn has_function(&self, name: &str) -> bool;

    fn function_body(&self, name: &str) -> Option<ImageAddress>;

    fn function_entries(&self, name: &str) -> Vec<ImageAddress> {
        let _ = name;
        Vec::new()
    }

    fn member(&self, type_name: &str, path: &[&str]) -> Option<Member>;

    fn function_name(&self, address: ImageAddress) -> Option<Arc<str>>;

    fn function_generics(&self, address: ImageAddress) -> Vec<(Arc<str>, String)> {
        let _ = address;
        Vec::new()
    }

    fn thread_local(&self, name: &str) -> Option<Result<ThreadLocal, Arc<str>>>;

    fn thread_local_within(
        &self,
        scope: &str,
        name: &str,
    ) -> Option<Result<ThreadLocal, Arc<str>>> {
        let _ = (scope, name);
        None
    }

    fn types_named(&self, name: &str) -> Vec<TypeReference> {
        let _ = name;
        Vec::new()
    }

    fn type_info(&self, ty: TypeReference) -> Option<&TypeInfo> {
        let _ = ty;
        None
    }

    fn same_type(&self, left: TypeReference, right: TypeReference) -> bool {
        left == right
    }

    fn source_path_ending(&self, suffix: &str) -> Option<std::path::PathBuf> {
        let _ = suffix;
        None
    }

    fn coroutine(&self, ty: TypeReference) -> Option<Result<&CoroutineInfo, &Arc<str>>> {
        let _ = ty;
        None
    }

    fn trait_object_type(&self, address: ImageAddress) -> Option<TypeReference> {
        let _ = address;
        None
    }

    fn coroutine_body(&self, ty: TypeReference) -> Option<ImageAddress> {
        let _ = ty;
        None
    }

    fn extension(&self, _tag: microscope_debuginfo::ExtensionTag) -> Option<&[u8]> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TargetThreadId(u64);

impl TargetThreadId {
    #[must_use]
    pub const fn new(value: u64) -> Option<Self> {
        if value == 0 { None } else { Some(Self(value)) }
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReportedLocal {
    pub name: Arc<str>,
    pub value: ReportedValue,

    pub block: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ReportedValue {
    Undefined,
    Null,
    Boolean(bool),
    Number(f64),
    String(Arc<str>),

    BigInt(Arc<str>),
    Symbol,

    Object(Arc<str>),

    Unavailable,

    Unknown,
}

pub type ReportedLocals = Result<Arc<[ReportedLocal]>, Arc<str>>;

/// Live target view at a single debugger stop (memory, threads, TLS, and
/// load bias).
pub trait RuntimeStop {
    fn reported_locals(&self, _frame: VirtualAddress) -> Option<ReportedLocals> {
        None
    }

    fn read(&self, address: VirtualAddress, bytes: &mut [u8]) -> bool;

    fn thread_pointer(&self, thread: ThreadId) -> Option<u64>;

    fn thread_local_address(
        &self,
        thread: ThreadId,
        place: ThreadLocal,
    ) -> Result<VirtualAddress, Arc<str>> {
        let offset = match place {
            ThreadLocal::Offset(offset) => offset,
            ThreadLocal::Slot(slot) => {
                let mut word = [0; 8];
                if !self.read(self.load_bias().wrapping_load(slot), &mut word) {
                    return Err(
                        "the slot of its offset from the thread pointer is unreadable".into(),
                    );
                }
                i64::from_le_bytes(word)
            }
            ThreadLocal::Dynamic(offset) => return self.module_thread_local(thread, offset),
            ThreadLocal::MachOTlv(descriptor) => {
                // Mach-O 24-byte `tlv_descriptor`:
                // - macOS 15/26/27 compact thunk (`ldr w*, [x0, #8]`):
                //   `{ thunk: u64, key: u32, offset: u32, metadata: u64 }`.
                // - macOS 14 (`ldr x*, [x0, #8]`):
                //   `{ thunk: u64, key: u64, offset: u64 }`.
                let mut desc = [0_u8; 24];
                if !self.read(self.load_bias().wrapping_load(descriptor), &mut desc) {
                    return Err("the Mach-O thread-local descriptor is unreadable".into());
                }
                let raw_thunk = u64::from_le_bytes([
                    desc[0], desc[1], desc[2], desc[3], desc[4], desc[5], desc[6], desc[7],
                ]);
                let thunk = raw_thunk & 0x0000_7fff_ffff_ffff;
                let mut insn_bytes = [0_u8; 4];
                let compact_32 = thunk != 0
                    && self.read(VirtualAddress::new(thunk), &mut insn_bytes)
                    && (u32::from_le_bytes(insn_bytes) & 0xffff_ffe0) == 0xb940_0800;
                let (key, offset) = if compact_32 {
                    (
                        u64::from(u32::from_le_bytes([desc[8], desc[9], desc[10], desc[11]])),
                        u64::from(u32::from_le_bytes([desc[12], desc[13], desc[14], desc[15]])),
                    )
                } else {
                    (
                        u64::from_le_bytes([
                            desc[8], desc[9], desc[10], desc[11], desc[12], desc[13], desc[14],
                            desc[15],
                        ]),
                        u64::from_le_bytes([
                            desc[16], desc[17], desc[18], desc[19], desc[20], desc[21], desc[22],
                            desc[23],
                        ]),
                    )
                };
                let pointer = self
                    .thread_pointer(thread)
                    .ok_or("the thread's thread pointer is unreadable")?;
                let slot_addr = pointer.wrapping_add(key.wrapping_mul(8));
                let mut base_bytes = [0_u8; 8];
                if !self.read(VirtualAddress::new(slot_addr), &mut base_bytes) {
                    return Err("the thread's Mach-O TLV slot is unreadable".into());
                }
                let base = u64::from_le_bytes(base_bytes);
                if base == 0 {
                    return Err(
                        "the thread-local variable is not yet initialized on this thread".into(),
                    );
                }
                return Ok(VirtualAddress::new(base.wrapping_add(offset)));
            }
        };
        let pointer = self
            .thread_pointer(thread)
            .ok_or("the thread's thread pointer is unreadable")?;
        Ok(VirtualAddress::new(pointer.wrapping_add_signed(offset)))
    }

    fn module_thread_local(
        &self,
        _thread: ThreadId,
        _offset: u64,
    ) -> Result<VirtualAddress, Arc<str>> {
        Err("the module's block of thread-local storage cannot be found here".into())
    }

    fn instruction(&self, thread: ThreadId) -> Option<VirtualAddress>;

    fn load_bias(&self) -> microscope_core::LoadBias;

    fn threads(&self) -> Vec<ThreadId>;

    fn main_thread(&self) -> Option<ThreadId> {
        None
    }

    fn target_thread_id(&self, _thread: ThreadId) -> Option<TargetThreadId> {
        None
    }

    fn target_thread_ids(&self, threads: &[ThreadId]) -> Vec<(ThreadId, TargetThreadId)> {
        threads
            .iter()
            .filter_map(|&thread| Some((thread, self.target_thread_id(thread)?)))
            .collect()
    }

    fn task_sets(&self) -> Vec<u64> {
        Vec::new()
    }

    fn blocked_futex(&self, _thread: ThreadId) -> Option<u64> {
        None
    }

    fn memory(&self) -> Option<&StopMemory> {
        None
    }

    fn runs(&self) -> bool {
        false
    }

    fn read_each(&self, reads: &mut [(VirtualAddress, &mut [u8])]) -> Vec<bool> {
        reads
            .iter_mut()
            .map(|(address, bytes)| self.read(*address, bytes))
            .collect()
    }
}

type ThreadIdPairs = Arc<[(ThreadId, TargetThreadId)]>;

/// Per-stop aligned block cache for target memory reads and thread identity
/// lookups.
///
/// Coalesces small struct-field reads into fixed-size blocks and tracks which
/// blocks were touched so non-stopping live stack walks (`stop.runs()`) can
/// batch-read pages via `read_each` to reduce tearing.
#[derive(Debug)]
pub struct StopMemory {
    blocks: std::cell::RefCell<std::collections::BTreeMap<u64, Block>>,
    thread_ids: std::cell::RefCell<Option<ThreadIdPairs>>,
    block: usize,
}

#[derive(Debug)]
struct Block {
    bytes: Option<Box<[u8]>>,
    used: std::cell::Cell<bool>,
}

impl Default for StopMemory {
    fn default() -> Self {
        Self::with_block(Self::BLOCK)
    }
}

impl StopMemory {
    pub const BLOCK: usize = 256;

    #[must_use]
    pub fn with_block(block: usize) -> Self {
        debug_assert!(block.is_power_of_two() && block <= 4096, "{block}");
        Self {
            blocks: std::cell::RefCell::default(),
            thread_ids: std::cell::RefCell::default(),
            block,
        }
    }

    pub const fn block(&self) -> usize {
        self.block
    }

    const MAX_BLOCKS: usize = 1 << 14;

    pub fn copy<E>(
        &self,
        at: u64,
        into: &mut [u8],
        read: impl FnOnce(VirtualAddress, &mut [u8]) -> Result<bool, E>,
    ) -> Result<Option<usize>, E> {
        let block = self.block as u64;
        let start = at - at % block;
        let offset = usize::try_from(at - start).unwrap_or(self.block);
        let copy = |held: &[u8], into: &mut [u8]| {
            let held = held.get(offset..)?;
            let copied = held.len().min(into.len());
            into.get_mut(..copied)?.copy_from_slice(held.get(..copied)?);
            Some(copied)
        };

        if let Some(kept) = self.blocks.borrow().get(&start) {
            kept.used.set(true);
            return Ok(kept.bytes.as_deref().and_then(|held| copy(held, into)));
        }

        let mut bytes = vec![0; self.block].into_boxed_slice();
        let read = read(VirtualAddress::new(start), &mut bytes)?.then_some(bytes);
        let copied = read.as_deref().and_then(|held| copy(held, into));
        let mut blocks = self.blocks.borrow_mut();
        if blocks.len() < Self::MAX_BLOCKS {
            blocks.insert(
                start,
                Block {
                    bytes: read,
                    used: std::cell::Cell::new(true),
                },
            );
        }

        Ok(copied)
    }

    pub fn prefetch(
        &self,
        starts: &[u64],
        read: impl FnOnce(&mut [(VirtualAddress, &mut [u8])]) -> Vec<bool>,
    ) {
        let block = self.block as u64;
        let held = self.blocks.borrow();
        let mut wanted: Vec<u64> = starts
            .iter()
            .filter(|&&start| start % block == 0 && !held.contains_key(&start))
            .copied()
            .collect();
        wanted.sort_unstable();
        wanted.dedup();
        wanted.truncate(Self::MAX_BLOCKS.saturating_sub(held.len()));
        drop(held);
        if wanted.is_empty() {
            return;
        }
        let mut buffers: Vec<Box<[u8]>> = wanted
            .iter()
            .map(|_| vec![0; self.block].into_boxed_slice())
            .collect();
        let mut reads: Vec<(VirtualAddress, &mut [u8])> = wanted
            .iter()
            .zip(buffers.iter_mut())
            .map(|(&start, bytes)| (VirtualAddress::new(start), &mut **bytes))
            .collect();
        let read = read(&mut reads);
        drop(reads);
        let mut blocks = self.blocks.borrow_mut();
        for ((start, bytes), read) in wanted.into_iter().zip(buffers).zip(read) {
            if read {
                blocks.insert(
                    start,
                    Block {
                        bytes: Some(bytes),
                        used: std::cell::Cell::new(false),
                    },
                );
            }
        }
    }

    pub fn used_blocks(&self) -> Vec<u64> {
        self.blocks
            .borrow()
            .iter()
            .filter(|(_, held)| held.used.get() && held.bytes.is_some())
            .map(|(&start, _)| start)
            .collect()
    }

    pub fn thread_identities(
        &self,
        expected_threads: &[ThreadId],
        read: impl FnOnce() -> Vec<(ThreadId, TargetThreadId)>,
    ) -> Arc<[(ThreadId, TargetThreadId)]> {
        let matches = |ids: &[(ThreadId, TargetThreadId)]| {
            ids.iter()
                .map(|(host, _)| *host)
                .eq(expected_threads.iter().copied())
        };
        if let Some(known) = &*self.thread_ids.borrow()
            && matches(known)
        {
            return Arc::clone(known);
        }

        let mut ids = read();
        ids.sort_unstable();
        ids.dedup();
        let ids: Arc<[_]> = ids.into();

        if matches(&ids) {
            *self.thread_ids.borrow_mut() = Some(Arc::clone(&ids));
        }
        ids
    }
}

pub const NODE_TASK_NOUN: (&str, &str) = ("handle", "handles");

pub const TASK_NOUNS: [(&str, &str); 3] = [go::TASK_NOUN, self::tokio::TASK_NOUN, NODE_TASK_NOUN];

pub const PYTHON_EXCEPTION_FILTERS: [ExceptionFilter; 2] = [
    ExceptionFilter {
        id: "python-raised",
        language: "Python",
        kind: microscope_core::LanguageExceptionKind::Raised,
        label: "Every Python exception",
        description: "Stop wherever Python code raises an exception, or one reaches Python code, \
                      whether or not the program then catches it",
        default: false,
    },
    ExceptionFilter {
        id: "python-uncaught",
        language: "Python",
        kind: microscope_core::LanguageExceptionKind::Unhandled,
        label: "Uncaught Python exceptions",
        description: "Stop where an exception leaves a thread's outermost Python frame, before \
                      Python prints its traceback",
        default: false,
    },
];

pub const NODE_EXCEPTION_FILTERS: [ExceptionFilter; 2] = [
    ExceptionFilter {
        id: "javascript-thrown",
        language: "JavaScript",
        kind: microscope_core::LanguageExceptionKind::Raised,
        label: "JavaScript: thrown",
        description: "Stop wherever JavaScript throws an exception or rejects a promise, whether \
                      or not the program then catches it",
        default: false,
    },
    ExceptionFilter {
        id: "javascript-uncaught",
        language: "JavaScript",
        kind: microscope_core::LanguageExceptionKind::Unhandled,
        label: "JavaScript: uncaught",
        description: "Stop where JavaScript throws an exception or rejects a promise that nothing \
                      catches, before Node reports it",
        default: false,
    },
];

pub const EXCEPTION_FILTERS: [ExceptionFilter; 8] = [
    go::EXCEPTION_FILTERS[0],
    go::EXCEPTION_FILTERS[1],
    go::EXCEPTION_FILTERS[2],
    rust::EXCEPTION_FILTERS[0],
    PYTHON_EXCEPTION_FILTERS[0],
    PYTHON_EXCEPTION_FILTERS[1],
    NODE_EXCEPTION_FILTERS[0],
    NODE_EXCEPTION_FILTERS[1],
];

pub fn detect(
    image: &Arc<dyn RuntimeImage + Send + Sync>,
) -> Vec<Result<Arc<dyn RuntimeModel>, Unbound>> {
    go::detect(Arc::clone(image))
        .into_iter()
        .chain(rust::detect(image).map(Ok))
        .chain(self::tokio::detect(image))
        .collect()
}

impl RuntimeImage for ModuleImage {
    fn target(&self) -> microscope_core::TargetDescription {
        Self::target(self)
    }

    fn producers(&self) -> Vec<&str> {
        Self::producers(self).collect()
    }

    fn extension(&self, tag: microscope_debuginfo::ExtensionTag) -> Option<&[u8]> {
        Self::extension(self, tag)
    }

    fn constant(&self, name: &str) -> Option<IntegerValue> {
        Self::constant(self, name)
    }

    fn has_function(&self, name: &str) -> bool {
        self.functions_named(name).next().is_some() || self.symbol_named(name).is_ok()
    }

    fn function_answering(&self, name: &str) -> Option<ImageSymbol> {
        let mut found = self
            .symbols_answering(name)
            .filter(|symbol| symbol.kind() == microscope_core::SymbolKind::Function);
        let symbol = found.next()?;
        found.next().is_none().then_some(ImageSymbol {
            address: symbol.address(),
            size: symbol
                .extent()
                .map(|extent| extent.range.end.get() - extent.range.start.get()),
        })
    }

    fn vtable_class(&self, address: ImageAddress) -> Option<(String, ImageAddress)> {
        Self::vtable_class(self, address)
    }

    fn symbol_at(&self, address: ImageAddress) -> Option<Arc<str>> {
        let symbol = self
            .symbolize(address)
            .filter(|symbol| symbol.offset == 0)?;
        Some(microscope_core::demangle::demangle(&symbol.name).map_or(symbol.name, Arc::from))
    }

    fn symbol(&self, name: &str) -> Option<ImageSymbol> {
        let symbol = self.symbol_named(name).ok()?;
        let size = symbol
            .extent()
            .map(|extent| extent.range)
            .or_else(|| symbol.storage())
            .map(|range| range.end.get() - range.start.get());
        Some(ImageSymbol {
            address: symbol.address(),
            size,
        })
    }

    fn functions_starting(&self, prefix: &str) -> Vec<ImageSymbol> {
        self.symbols()
            .filter(|symbol| {
                symbol.kind() == microscope_core::SymbolKind::Function
                    && symbol.name().starts_with(prefix)
            })
            .filter_map(|symbol| {
                let range = symbol.extent()?.range;
                Some(ImageSymbol {
                    address: symbol.address(),
                    size: Some(range.end.get() - range.start.get()),
                })
            })
            .collect()
    }

    fn function_entries(&self, name: &str) -> Vec<ImageAddress> {
        self.functions_called(name)
            .flat_map(|function| self.instances_for_function(function.id()))
            .filter(|instance| {
                matches!(
                    instance.kind(),
                    microscope_core::CodeInstanceKind::OutOfLine
                )
            })
            .filter_map(|instance| instance.ranges().map(|range| range.start).min())
            .collect()
    }

    fn function_body(&self, name: &str) -> Option<ImageAddress> {
        let entry = self.symbol_named(name).ok()?.address();
        let instance = self.locate(entry).physical_instance?;
        self.recommended_entries_for_instance(instance)
            .filter(|body| {
                matches!(
                    body.provenance,
                    EntryProvenance::AnalyzedPrologue | EntryProvenance::Statement
                ) && body.address > entry
            })
            .map(|body| body.address)
            .min()
    }

    fn member(&self, type_name: &str, path: &[&str]) -> Option<Member> {
        let mut ty = self.types_named_exactly(type_name).next()?;
        let mut offset = 0_u64;

        for name in path {
            let TypeKind::Record { members, .. } = &representation(self, ty)?.kind else {
                return None;
            };

            let member = members
                .iter()
                .find(|member| member.name.as_deref() == Some(*name))?;
            let RecordMemberLayout::ByteOffset(at) = member.layout else {
                return None;
            };

            offset = offset.checked_add(at)?;
            ty = self.type_info(member.type_ref)?;
        }

        Some(Member {
            offset,
            size: representation(self, ty)?.byte_size?,
        })
    }

    fn thread_local(&self, name: &str) -> Option<Result<ThreadLocal, Arc<str>>> {
        Self::thread_local(self, name)
    }

    fn thread_local_within(
        &self,
        scope: &str,
        name: &str,
    ) -> Option<Result<ThreadLocal, Arc<str>>> {
        Self::thread_local_within(self, scope, name)
    }

    fn types_named(&self, name: &str) -> Vec<TypeReference> {
        Self::types_named(self, name)
            .into_iter()
            .filter(|ty| {
                Self::type_info(self, *ty).is_some_and(|info| {
                    let mut qualified = info
                        .identity
                        .as_ref()
                        .map(|identity| identity.path.join("::"))
                        .unwrap_or_default();
                    if !qualified.is_empty() {
                        qualified.push_str("::");
                    }

                    qualified.push_str(&info.name);
                    qualified == name
                })
            })
            .collect()
    }

    fn type_info(&self, ty: TypeReference) -> Option<&TypeInfo> {
        Self::type_info(self, ty)
    }

    fn same_type(&self, left: TypeReference, right: TypeReference) -> bool {
        left == right || Self::same_type(self, left, right)
    }

    fn source_path_ending(&self, suffix: &str) -> Option<std::path::PathBuf> {
        self.source_files()
            .iter()
            .find(|file| file.path.ends_with(suffix))
            .map(|file| file.path.to_path_buf())
    }

    fn coroutine(&self, ty: TypeReference) -> Option<Result<&CoroutineInfo, &Arc<str>>> {
        Self::coroutine(self, ty.id)
    }

    fn trait_object_type(&self, address: ImageAddress) -> Option<TypeReference> {
        Self::trait_object_type(self, address)
    }

    fn coroutine_body(&self, ty: TypeReference) -> Option<ImageAddress> {
        if ty.image != self.id() {
            return None;
        }

        let mut starts = self
            .coroutine_functions(ty.id)
            .into_iter()
            .flat_map(|function| self.instances_for_function(function.id()))
            .filter(|instance| {
                matches!(
                    instance.kind(),
                    microscope_core::CodeInstanceKind::OutOfLine
                )
            })
            .filter_map(|instance| instance.ranges().map(|range| range.start).min());
        let first = starts.next()?;

        starts.all(|start| start == first).then_some(first)
    }

    fn function_generics(&self, address: ImageAddress) -> Vec<(Arc<str>, String)> {
        let Some(function) = self
            .locate(address)
            .physical_instance
            .and_then(|instance| self.code_instance(instance))
            .and_then(|instance| self.function(instance.function()))
        else {
            return Vec::new();
        };

        function
            .generics()
            .filter_map(|(name, id)| {
                let ty = self.type_info(TypeReference {
                    image: self.id(),
                    id,
                })?;
                Some((Arc::from(name), ty.qualified_name()))
            })
            .collect()
    }

    fn function_name(&self, address: ImageAddress) -> Option<Arc<str>> {
        let location = self.locate(address);
        location
            .physical_instance
            .and_then(|instance| self.code_instance(instance))
            .and_then(|instance| self.function(instance.function()))
            .map(|function| Arc::from(function.name()))
            .or_else(|| self.symbolize(address).map(|symbol| symbol.name))
    }
}

pub fn representation<'a>(image: &'a ModuleImage, mut ty: &'a TypeInfo) -> Option<&'a TypeInfo> {
    for _ in 0..16 {
        match &ty.kind {
            TypeKind::Named { target, .. } => ty = image.type_info((*target)?)?,
            TypeKind::Modified { target, .. } => ty = image.type_info(*target)?,
            _ => return Some(ty),
        }
    }

    None
}

#[cfg(test)]
mod tests;
