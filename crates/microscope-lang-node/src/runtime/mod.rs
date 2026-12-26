//! `Node.js` and V8 runtime model for stack unwinding, value inspection, async await chains,
//! `libuv` tasks, and native inspector coordination.
//!
//! Reads V8 heap and stack state out of process via versioned layouts, and integrates with
//! `Node.js`'s built-in inspector for breakpoints, stepping, and local-name recovery.

mod access;
mod awaits;
mod call_sites;
mod collections;
mod compiled;
mod constructors;
mod errors;
mod exceptions;
mod frames;
pub mod functions;
mod inspect;
pub mod inspector;

pub use exceptions::EXCEPTION_FILTERS;
mod lineage;
mod live;
mod lookup;
mod names;
mod napi;
mod native_inspector;
mod objects;
mod own;
mod pool;
mod positions;
mod present;
mod properties;
mod sampled;
mod scripts;
mod tasks;
mod timers;
mod translation;
mod typed;
mod values;
mod variables;
mod watches;

use std::path::Path;
use std::sync::Arc;

use crate::layout::{DispatchTable, EmbeddedBlob, NodeRelease, NodeTasks, V8Layout, V8Version};
use microscope_core::inspection::InspectionBudget;
use microscope_core::{AddressRange, ImageAddress, StackSegment, ThreadId, VirtualAddress};
use microscope_debuginfo::ThreadLocal;
use microscope_debuginfo::unwind::RegisterFile;
use microscope_runtimes::runtime_model::{
    AssignedBinding, BindingReach, CodeFrame, DescribedFrame, FrameReplacer, HeldIdentity,
    InterpretedChild, InterpretedFailure, InterpretedFrameRef, InterpretedHandle, InterpretedLocal,
    InterpretedName, InterpretedOperand, InterpretedPlace, InterpretedRuntime, InterpretedSlot,
    InterpretedStep, InterpretedWatch, JitCodeRuntime, LiveFrames, LiveThread,
    NativeInspectorRuntime, ObjectTypes, Partial, RuntimeImage, RuntimeModel, RuntimeStop,
    RuntimeTask, SampledCodeFrame, StopMemory, TaskContext, TaskPage, TaskRef, TaskRuntime,
    ThreadActivity, ThreadHolding, Unbound,
};

fn function_place(name: &str) -> Result<Vec<microscope_core::ManagedPlace>, Arc<str>> {
    if name.is_empty() {
        return Err("a JavaScript function breakpoint needs a function name".into());
    }
    if name.contains('.') {
        return Err(format!(
            "V8 names a function by its own name, so js:{name} matches nothing; use js:{}",
            name.rsplit('.').next().unwrap_or(name)
        )
        .into());
    }
    Ok(vec![microscope_core::ManagedPlace::Function {
        name: name.into(),
    }])
}

pub const TASK_NOUN: (&str, &str) = ("handle", "handles");

pub const SCRIPT_EXTENSIONS: &[&str] = &["js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx"];

const GET_TARGET_IDS: [&str; 2] = [
    "_ZN4node9inspector19InspectorIoDelegate12GetTargetIdsB5cxx11Ev",
    "_ZN4node9inspector19InspectorIoDelegate12GetTargetIdsEv",
];
const LIBSTDCPP_MESSAGE_RECEIVED: &str = "_ZN4node9inspector19InspectorIoDelegate15MessageReceivedEiRKNSt7__cxx1112basic_stringIcSt11char_traitsIcESaIcEEE";
const LIBCXX_MESSAGE_RECEIVED: &str = "_ZN4node9inspector19InspectorIoDelegate15MessageReceivedEiRKNSt3__112basic_stringIcNS2_11char_traitsIcEENS2_9allocatorIcEEEE";
const MESSAGE_RECEIVED: [&str; 2] = [LIBSTDCPP_MESSAGE_RECEIVED, LIBCXX_MESSAGE_RECEIVED];

fn detect_string_abi(image: &dyn RuntimeImage) -> native_inspector::CppStringAbi {
    use microscope_core::{Architecture, TargetOs};
    use native_inspector::CppStringAbi;

    let target = image.target();
    let uses_libcxx = image.symbol(LIBCXX_MESSAGE_RECEIVED).is_some()
        || (image.symbol(LIBSTDCPP_MESSAGE_RECEIVED).is_none() && target.os == TargetOs::Macos);
    if !uses_libcxx {
        CppStringAbi::Libstdcxx
    } else if (target.os, target.architecture) == (TargetOs::Macos, Architecture::Aarch64) {
        CppStringAbi::LibcxxAltMsb
    } else {
        CppStringAbi::LibcxxLsb
    }
}

const BUILTIN_PREFIX: &str = "Builtins_";

const LIVE_BLOCK: usize = 4096;

const MOST_PAGED_THREADS: usize = 4096;

const PERFORM_GARBAGE_COLLECTION: &str = "_ZN2v88internal4Heap24PerformGarbageCollectionENS0_16GarbageCollectorENS0_23GarbageCollectionReasonEPKc";

const FRAME_BUILDERS: &[&str] = &[
    "Builtins_InterpreterEntryTrampoline",
    "Builtins_InterpreterEntryTrampolineForProfiling",
    "Builtins_BaselineOutOfLinePrologue",
    "Builtins_BaselineOutOfLinePrologueDeopt",
];

const ON_STACK_REPLACEMENT: &[(&str, u8)] = &[
    ("Builtins_InterpreterOnStackReplacement", 1),
    ("Builtins_BaselineOnStackReplacement", 0),
];

/// Zero-DWARF V8 frame resolver built from ELF symbols alone.
///
/// Allows `output_drained` to read live V8 heap strings and script locations while full
/// C++ DWARF debuginfo is still loading.
#[derive(Debug)]
pub struct EarlyV8Naming {
    version: V8Version,
    layout: V8Layout,
    builtins: Option<AddressRange<ImageAddress>>,
    table: std::sync::Mutex<scripts::Table>,
}

impl EarlyV8Naming {
    #[must_use]
    pub fn new(
        runtime: &crate::layout::V8Runtime,
        builtins: Option<AddressRange<ImageAddress>>,
    ) -> Option<Self> {
        Some(Self {
            version: runtime.version,
            layout: runtime.layout.as_ref().ok()?.clone(),
            builtins,
            table: std::sync::Mutex::default(),
        })
    }

    #[must_use]
    pub fn owns_code(&self, address: ImageAddress) -> bool {
        self.builtins
            .is_some_and(|range| range.start <= address && address < range.end)
    }

    pub fn sampled_code_frame(
        &self,
        stop: &dyn RuntimeStop,
        frame: &SampledCodeFrame,
    ) -> Option<Vec<microscope_core::RecordedFrame>> {
        let reader = objects::Reader {
            stop,
            layout: &self.layout,
            version: self.version,
            charge: None,
            blocks: stop.memory(),
        };
        let mut table = self
            .table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sampled::describe(
            &reader,
            &mut table,
            positions::Encoding::of(self.version),
            frame,
        )
    }
}

pub fn detect(
    image: &Arc<dyn RuntimeImage + Send + Sync>,
) -> Option<Result<Arc<dyn RuntimeModel>, Unbound>> {
    let runtime = crate::runtime_from_runtime_image(image.as_ref())?;
    let reading = runtime
        .layout
        .map_err(|reason| format!("the JavaScript frames cannot be read: {reason}").into());
    let statics = Statics {
        isolate: image.thread_local(crate::layout::CURRENT_ISOLATE),
        dispatch_table: runtime.dispatch_table,
        awaits: await_builtins(image.as_ref(), runtime.version),
        handlers: bytecode_handlers(image.as_ref()),
    };
    Some(Ok(Arc::new(NodeRuntime {
        version: runtime.version,
        reading,
        builtins: builtins(image.as_ref()),
        blob: runtime.embedded_blob.ok(),
        writer: writer(runtime.version, runtime.node),
        statics,
        table: std::sync::Mutex::default(),
        pages: std::sync::Mutex::default(),
        inspector_hook: runtime
            .inspector
            .as_ref()
            .ok()
            .map(|layout| layout.targets.entry)
            .or_else(|| {
                GET_TARGET_IDS
                    .iter()
                    .find_map(|name| image.symbol(name).map(|symbol| symbol.address))
            }),
        native_entry: image.symbol(napi::INVOKE).map(|symbol| symbol.address),
        collector: image
            .symbol(PERFORM_GARBAGE_COLLECTION)
            .map(|symbol| symbol.address),
        replacers: ON_STACK_REPLACEMENT
            .iter()
            .filter_map(|&(name, links)| {
                image.symbol(name).map(|symbol| FrameReplacer {
                    entry: symbol.address,
                    links,
                })
            })
            .collect(),
        frame_builders: FRAME_BUILDERS
            .iter()
            .filter_map(|name| {
                let symbol = image.symbol(name)?;
                Some(AddressRange {
                    start: symbol.address,
                    end: symbol.address.checked_add(symbol.size?)?,
                })
            })
            .collect(),
        inspector_signal_handler: runtime
            .inspector
            .as_ref()
            .ok()
            .map(|layout| layout.signal_handler),
        inspector_close_functions: runtime
            .inspector
            .as_ref()
            .ok()
            .and_then(|layout| layout.close),
        inspector_received: MESSAGE_RECEIVED
            .iter()
            .find_map(|name| image.symbol(name).map(|symbol| symbol.address)),
        native_inspector: runtime.inspector,
        inspector_id: std::sync::Mutex::default(),
        tasks: runtime.tasks,
        entry_stack: runtime.entry_stack,
        architecture: image.target().architecture,
        string_abi: detect_string_abi(image.as_ref()),
        image: Arc::clone(image),
    })))
}

fn writer(version: V8Version, node: Result<NodeRelease, Arc<str>>) -> present::Writer {
    node.map_or_else(
        |reason| {
            let major = match version.major {
                ..=12 => 22,
                13 => 24,
                _ => 26,
            };
            present::Writer {
                release: NodeRelease {
                    major,
                    minor: 0,
                    patch: 0,
                },
                assumed: Some(
                    format!(
                        "could not tell which Node release built the module ({reason}); \
                         showing the value as Node {major}.0.0 prints it"
                    )
                    .into(),
                ),
            }
        },
        |release| present::Writer {
            release,
            assumed: None,
        },
    )
}

#[derive(Debug)]
struct Statics {
    isolate: Option<Result<ThreadLocal, Arc<str>>>,
    dispatch_table: Result<Option<DispatchTable>, Arc<str>>,

    handlers: Vec<AddressRange<ImageAddress>>,
    awaits: Result<awaits::Builtins, Arc<str>>,
}

/// Validates the static V8 builtin numbering table against the binary's sorted `Builtins_*`
/// symbols so async resume closures are only matched when builtin IDs are proven to agree.
fn await_builtins(
    image: &(dyn RuntimeImage + Send + Sync),
    version: V8Version,
) -> Result<awaits::Builtins, Arc<str>> {
    let (count, numbers) = crate::layout::builtins(version)?;
    let mut addresses: Vec<ImageAddress> = image
        .functions_starting(BUILTIN_PREFIX)
        .into_iter()
        .map(|symbol| symbol.address)
        .collect();
    if addresses.is_empty() {
        return Ok(numbers);
    }
    addresses.sort_unstable();
    addresses.dedup();
    if addresses.len() != count as usize {
        return Err(format!(
            "the module has {} builtins, where V8 {}.{} has {count}",
            addresses.len(),
            version.major,
            version.minor
        )
        .into());
    }
    for (builtin, number) in numbers {
        let name = usize::try_from(*number)
            .ok()
            .and_then(|index| addresses.get(index))
            .and_then(|address| image.symbol_at(*address));
        if name
            .as_deref()
            .and_then(|name| name.strip_prefix(BUILTIN_PREFIX))
            != Some(builtin.name())
        {
            return Err(format!(
                "the module's builtin {number} is {}, not {}",
                name.as_deref().unwrap_or("unnamed"),
                builtin.name()
            )
            .into());
        }
    }
    Ok(numbers)
}

fn builtins(image: &(dyn RuntimeImage + Send + Sync)) -> Option<AddressRange<ImageAddress>> {
    let symbols = image.functions_starting(BUILTIN_PREFIX);
    let start = symbols.iter().map(|symbol| symbol.address).min()?;
    let end = symbols
        .iter()
        .filter_map(|symbol| symbol.address.checked_add(symbol.size?))
        .max()?;
    debug_assert!(
        start <= end,
        "the builtins end at {end:?}, before their first starts at {start:?}"
    );
    Some(AddressRange { start, end })
}

fn bytecode_handlers(image: &(dyn RuntimeImage + Send + Sync)) -> Vec<AddressRange<ImageAddress>> {
    let mut ranges = image
        .functions_starting(BUILTIN_PREFIX)
        .into_iter()
        .filter(|symbol| {
            image
                .symbol_at(symbol.address)
                .is_some_and(|name| name.ends_with("Handler"))
        })
        .filter_map(|symbol| {
            Some(AddressRange {
                start: symbol.address,
                end: symbol.address.checked_add(symbol.size?)?,
            })
        })
        .collect::<Vec<_>>();
    ranges.sort_unstable_by_key(|range| range.start);
    let mut merged: Vec<AddressRange<ImageAddress>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    debug_assert!(
        merged
            .windows(2)
            .all(|pair| matches!(pair, [a, b] if a.end < b.start)),
        "the bytecode handlers' {} ranges are not sorted and apart",
        merged.len()
    );
    merged
}

fn current_isolate(
    stop: &dyn RuntimeStop,
    thread: ThreadId,
    place: ThreadLocal,
) -> Result<u64, Arc<str>> {
    let slot = stop.thread_local_address(thread, place)?;
    let mut word = [0; 8];
    if !stop.read(slot, &mut word) {
        return Err("the thread's current isolate is unreadable".into());
    }
    Ok(u64::from_le_bytes(word))
}

#[derive(Debug)]
struct NodeRuntime {
    version: V8Version,

    reading: Result<V8Layout, Arc<str>>,
    builtins: Option<AddressRange<ImageAddress>>,

    blob: Option<EmbeddedBlob>,

    writer: present::Writer,
    statics: Statics,

    table: std::sync::Mutex<scripts::Table>,

    pages: std::sync::Mutex<std::collections::BTreeMap<ThreadId, Vec<u64>>>,

    inspector_hook: Option<ImageAddress>,

    native_entry: Option<ImageAddress>,

    collector: Option<ImageAddress>,

    replacers: Vec<FrameReplacer>,

    frame_builders: Vec<AddressRange<ImageAddress>>,
    inspector_signal_handler: Option<ImageAddress>,
    native_inspector: Result<crate::layout::NodeInspector, Arc<str>>,
    inspector_id: std::sync::Mutex<Option<native_inspector::IdPlace>>,
    inspector_close_functions: Option<(ImageAddress, ImageAddress)>,

    inspector_received: Option<ImageAddress>,

    tasks: Result<NodeTasks, Arc<str>>,

    entry_stack: Result<u64, Arc<str>>,

    architecture: microscope_core::Architecture,
    string_abi: native_inspector::CppStringAbi,

    image: Arc<dyn RuntimeImage + Send + Sync>,
}

impl NodeRuntime {
    fn reading<T>(
        &self,
        stop: &dyn RuntimeStop,
        budget: &mut InspectionBudget,
        read: impl FnOnce(&objects::Reader<'_>) -> Result<T, objects::Problem>,
    ) -> Result<T, objects::Problem> {
        let layout = self.reading.as_ref().map_err(Arc::clone)?;
        let budget = std::cell::RefCell::new(budget);
        let read_now = StopMemory::default();
        let charge = |bytes: usize| -> Result<(), objects::Problem> {
            budget
                .borrow_mut()
                .consume_memory(bytes)
                .map_err(|exhaustion| {
                    microscope_core::VariableUnavailableReason::InspectionLimit(exhaustion)
                        .to_string()
                        .into()
                })
        };
        let reader = objects::Reader {
            stop,
            layout,
            version: self.version,
            charge: Some(&charge),
            blocks: Some(stop.memory().unwrap_or(&read_now)),
        };
        read(&reader)
    }

    fn all_tasks(&self, stop: &dyn RuntimeStop) -> (Vec<RuntimeTask>, Vec<Arc<str>>) {
        let walked = self.walk(stop, tasks::listed);
        let (mut found, mut gaps) = match walked {
            Ok(walked) => walked,
            Err(reason) => {
                return (
                    Vec::new(),
                    vec![format!("Node's tasks cannot be read: {reason}").into()],
                );
            }
        };
        match self.pool(stop) {
            Some(Ok(pool)) => found.extend(pool.busy.into_iter().map(pool::job)),
            Some(Err(problem)) => {
                gaps.push(format!("libuv's thread-pool jobs cannot be read: {problem}").into());
            }
            None => gaps.push(
                "libuv's thread-pool jobs are not listed: the module does not link libuv's pool, \
                 which a shared libuv keeps"
                    .into(),
            ),
        }
        (found, gaps)
    }

    fn walk<T>(
        &self,
        stop: &dyn RuntimeStop,
        walk: impl FnOnce(&mut tasks::Walk<'_>, ThreadLocal) -> T,
    ) -> Result<T, Arc<str>> {
        let layout = self.reading.as_ref().map_err(Arc::clone)?;
        let tasks = self.tasks.as_ref().map_err(Arc::clone)?;
        let isolate = match &self.statics.isolate {
            Some(Ok(place)) => *place,
            Some(Err(reason)) => {
                return Err(format!("no thread's isolate can be found: {reason}").into());
            }
            None => return Err("the module names no current isolate".into()),
        };
        let reader = objects::Reader {
            stop,
            layout,
            version: self.version,
            charge: None,
            blocks: stop.memory(),
        };
        let mut table = self
            .table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(walk(
            &mut tasks::Walk {
                reader,
                layout: tasks,
                image: self.image.as_ref(),
                table: &mut table,
            },
            isolate,
        ))
    }

    fn pool(&self, stop: &dyn RuntimeStop) -> Option<Result<pool::Pool, Arc<str>>> {
        let tasks = self.tasks.as_ref().ok()?;
        let uv = tasks.pool.as_ref()?;
        let layout = match &self.reading {
            Ok(layout) => layout,
            Err(reason) => return Some(Err(Arc::clone(reason))),
        };
        let reader = objects::Reader {
            stop,
            layout,
            version: self.version,
            charge: None,
            blocks: stop.memory(),
        };
        Some(pool::read(&reader, uv))
    }

    fn expression<T>(
        &self,
        stop: &dyn RuntimeStop,
        budget: &mut InspectionBudget,
        read: impl FnOnce(&objects::Reader<'_>) -> Result<T, objects::Problem>,
    ) -> Result<T, InterpretedFailure> {
        self.reading(stop, budget, read).map_err(|problem| {
            InterpretedFailure::Unavailable(
                microscope_core::VariableUnavailableReason::Interpreted(problem),
            )
        })
    }

    fn stored_builtins(&self, stop: &dyn RuntimeStop) -> Option<AddressRange<VirtualAddress>> {
        self.stored_builtins_read(stop, |address, bytes| stop.read(address, bytes))
    }

    fn stored_builtins_read(
        &self,
        stop: &dyn RuntimeStop,
        read: impl Fn(VirtualAddress, &mut [u8]) -> bool,
    ) -> Option<AddressRange<VirtualAddress>> {
        let blob = self.blob?;
        let bias = stop.load_bias();
        let mut pointer = [0; 8];
        let mut size = [0; 4];
        if !read(bias.load(blob.code)?, &mut pointer)
            || !read(bias.load(blob.code_size)?, &mut size)
        {
            return None;
        }
        let start = u64::from_le_bytes(pointer);
        let size = u64::from(u32::from_le_bytes(size));
        if start == 0 || size == 0 {
            return None;
        }
        Some(AddressRange {
            start: VirtualAddress::new(start),
            end: VirtualAddress::new(start.checked_add(size)?),
        })
    }
}

impl RuntimeModel for NodeRuntime {
    fn own_source(&self, path: &Path) -> bool {
        path.to_str().is_some_and(|path| path.starts_with("node:"))
    }

    fn task_runtime(&self) -> Option<&dyn TaskRuntime> {
        Some(self)
    }

    fn interpreted_runtime(&self) -> Option<&dyn InterpretedRuntime> {
        Some(self)
    }

    fn jit_code(&self) -> Option<&dyn JitCodeRuntime> {
        Some(self)
    }

    fn native_inspector(&self) -> Option<&dyn NativeInspectorRuntime> {
        Some(self)
    }
}

impl JitCodeRuntime for NodeRuntime {
    fn frame_pointer_code(&self) -> Vec<AddressRange<ImageAddress>> {
        self.statics.handlers.clone()
    }

    fn thread_holding(&self, stop: &dyn RuntimeStop, thread: ThreadId) -> Option<ThreadHolding> {
        let identity = match &self.statics.isolate {
            Some(Ok(place)) => match current_isolate(stop, thread, *place) {
                Ok(0) => return None,
                Ok(isolate) => Ok(HeldIdentity::new(isolate)),
                Err(reason) => Err(reason),
            },
            Some(Err(reason)) => Err(format!("its variable cannot be found: {reason}").into()),
            None => Err("the module names no current isolate".into()),
        };
        Some(ThreadHolding {
            kind: "isolate",
            identity,
        })
    }

    fn collector(&self) -> Option<ImageAddress> {
        self.collector
    }

    fn stack_frame_builders(&self) -> Option<Vec<AddressRange<ImageAddress>>> {
        Some(self.frame_builders.clone())
    }

    fn frame_replacers(&self) -> Vec<FrameReplacer> {
        self.replacers.clone()
    }

    fn interpreted_place(
        &self,
        stop: &dyn RuntimeStop,
        frame: VirtualAddress,
        watched: VirtualAddress,
    ) -> Result<InterpretedPlace, Arc<str>> {
        let mut budget = InspectionBudget::new(microscope_core::InspectionLimits::default());
        self.reading(stop, &mut budget, |reader| {
            watches::place(reader, frame.get(), watched.get())?
                .ok_or_else(|| "the frame no longer reaches the watched word".into())
        })
    }

    fn interpreted_placed(
        &self,
        stop: &dyn RuntimeStop,
        frame: VirtualAddress,
        place: InterpretedPlace,
    ) -> Result<InterpretedWatch, Arc<str>> {
        let mut budget = InspectionBudget::new(microscope_core::InspectionLimits::default());
        self.reading(stop, &mut budget, |reader| {
            watches::placed(reader, frame.get(), place)
        })
    }

    fn owns_code(&self, address: ImageAddress) -> bool {
        self.builtins
            .is_some_and(|range| range.start <= address && address < range.end)
    }

    fn process_code(&self, stop: &dyn RuntimeStop) -> Vec<AddressRange<VirtualAddress>> {
        if self.builtins.is_some() {
            return Vec::new();
        }
        self.stored_builtins(stop).into_iter().collect()
    }

    fn owns_generated_code(&self) -> bool {
        true
    }

    fn code_frame(&self, stop: &dyn RuntimeStop, frame: &CodeFrame<'_>) -> Option<DescribedFrame> {
        let layout = self.reading.as_ref().ok()?;
        let reader = objects::Reader {
            stop,
            layout,
            version: self.version,
            charge: None,
            blocks: stop.memory(),
        };
        let mut table = self
            .table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        frames::describe(
            &reader,
            &mut table,
            positions::Encoding::of(self.version),
            &self.statics,
            self.architecture,
            frame,
        )
    }

    fn live_frames(&self, stop: &dyn RuntimeStop, thread: &LiveThread<'_>) -> Option<LiveFrames> {
        let unread = |reason: String| Some(LiveFrames::Unread(reason.into()));
        let layout = match &self.reading {
            Ok(layout) => layout,
            Err(reason) => return Some(LiveFrames::Unread(Arc::clone(reason))),
        };
        let isolate = match &self.statics.isolate {
            Some(Ok(place)) => *place,
            Some(Err(reason)) => {
                return unread(format!("no thread's isolate can be found: {reason}"));
            }
            None => return unread("the module names no current isolate".to_owned()),
        };
        let entry_stack = match &self.entry_stack {
            Ok(offset) => *offset,
            Err(reason) => {
                return unread(format!(
                    "where an isolate keeps the isolates its thread entered before is not \
                     known: {reason}"
                ));
            }
        };
        let read_now = StopMemory::with_block(LIVE_BLOCK);
        let lock_pages = || {
            self.pages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        let reading_now = stop.memory().is_none();
        if reading_now {
            let pages = lock_pages()
                .get(&thread.thread)
                .cloned()
                .unwrap_or_default();
            read_now.prefetch(&pages, |reads| stop.read_each(reads));
        }
        let reader = objects::Reader {
            stop,
            layout,
            version: self.version,
            charge: None,
            blocks: Some(stop.memory().unwrap_or(&read_now)),
        };
        let mut table = self
            .table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut context = live::Context {
            table: &mut table,
            encoding: positions::Encoding::of(self.version),
            statics: &self.statics,
            architecture: self.architecture,
            isolate,
            entry_stack,
            builtins: self.builtins,
            stored_builtins: self.stored_builtins_read(stop, |address, bytes| {
                reader.bytes_into(address.get(), bytes).is_ok()
            }),
        };
        let read = live::read(stop, &reader, &mut context, thread);
        drop(table);
        if reading_now {
            let mut pages = lock_pages();
            if pages.len() >= MOST_PAGED_THREADS && !pages.contains_key(&thread.thread) {
                pages.clear();
            }
            pages.insert(thread.thread, read_now.used_blocks());
            let kept = pages.len();
            drop(pages);
            debug_assert!(
                kept <= MOST_PAGED_THREADS,
                "the pages of {kept} threads are kept, past {MOST_PAGED_THREADS}"
            );
        }
        Some(read)
    }

    fn sampled_code_frame(
        &self,
        stop: &dyn RuntimeStop,
        frame: &SampledCodeFrame,
    ) -> Option<Vec<microscope_core::RecordedFrame>> {
        let layout = self.reading.as_ref().ok()?;
        let reader = objects::Reader {
            stop,
            layout,
            version: self.version,
            charge: None,
            blocks: stop.memory(),
        };
        let mut table = self
            .table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        sampled::describe(
            &reader,
            &mut table,
            positions::Encoding::of(self.version),
            frame,
        )
    }
}

impl TaskRuntime for NodeRuntime {
    fn task_noun(&self) -> &'static str {
        TASK_NOUN.0
    }

    fn tasks(
        &self,
        stop: &dyn RuntimeStop,
        start: u64,
        limit: usize,
        _program_only: bool,
    ) -> Partial<TaskPage> {
        let _span = crate::span!("node tasks");
        let (all, gaps) = self.all_tasks(stop);
        let start = usize::try_from(start).unwrap_or(usize::MAX);
        let tasks: Vec<_> = all.iter().skip(start).take(limit).cloned().collect();
        let end = start.saturating_add(tasks.len());
        Partial {
            value: TaskPage {
                tasks,
                next: (end < all.len()).then_some(end as u64),
            },
            gaps: if start == 0 { gaps } else { Vec::new() },
        }
    }

    fn thread_activity(&self, stop: &dyn RuntimeStop, thread: ThreadId) -> ThreadActivity {
        match self.pool(stop) {
            Some(Ok(pool)) if pool.busy.contains(&thread) => ThreadActivity::Task {
                number: tasks::pool_job(thread),
                stack: StackSegment::Thread,
            },
            None | Some(Ok(_)) => ThreadActivity::Outside,
            Some(Err(problem)) => ThreadActivity::Unknown(problem),
        }
    }

    fn task_context(
        &self,
        stop: &dyn RuntimeStop,
        task: TaskRef,
    ) -> Result<Option<TaskContext>, Arc<str>> {
        if let Some(thread) = tasks::pool_thread(task.number) {
            return match self.pool(stop) {
                Some(Ok(pool)) if pool.busy.contains(&thread) => {
                    Ok(Some(TaskContext::OnThread(thread)))
                }
                Some(Err(problem)) => Err(problem),
                _ => Ok(None),
            };
        }
        let stackless = || "it has no frames because it does not run until Node calls its callback";
        if let Some(locator) = task.locator
            && self.walk(stop, |walk, isolate| {
                tasks::located(walk, isolate, task.number, locator)
            }) == Ok(Ok(true))
        {
            return Err(stackless().into());
        }
        let (all, _) = self.all_tasks(stop);
        if all.iter().any(|listed| listed.number == task.number) {
            return Err(stackless().into());
        }
        Ok(None)
    }
}

impl NativeInspectorRuntime for NodeRuntime {
    fn inspector_hook(&self) -> Option<ImageAddress> {
        self.inspector_hook
    }

    fn native_entry(&self) -> Option<ImageAddress> {
        self.native_entry
    }

    fn native_callee(
        &self,
        stop: &dyn RuntimeStop,
        registers: &RegisterFile,
    ) -> Result<microscope_core::VirtualAddress, Arc<str>> {
        let first_arg = *microscope_debuginfo::unwind::arguments(self.architecture)
            .first()
            .ok_or("the architecture has no first argument register")?;
        let info = registers
            .get(first_arg)
            .ok_or("the call's info is not in its first argument register")?;
        let mut budget = InspectionBudget::new(microscope_core::InspectionLimits::default());
        self.reading(stop, &mut budget, |reader| {
            napi::callback(reader, self.version, info)
        })
        .map(microscope_core::VirtualAddress::new)
    }

    fn inspector_target(
        &self,
        stop: &dyn RuntimeStop,
        caller: VirtualAddress,
        delegate: VirtualAddress,
    ) -> Result<Option<Arc<str>>, Arc<str>> {
        native_inspector::target(
            self.native_inspector.as_ref().map_err(Clone::clone)?,
            stop,
            caller,
            delegate,
            self.string_abi,
        )
    }

    fn inspector_signal_handler(&self) -> Option<ImageAddress> {
        self.inspector_signal_handler
    }

    fn inspector_close_functions(&self) -> Option<(ImageAddress, ImageAddress)> {
        self.inspector_close_functions
    }

    fn inspector_startup_hooks(&self) -> Option<[ImageAddress; 3]> {
        let startup = self.native_inspector.as_ref().ok()?.startup?;
        Some([startup.before_wait, startup.after_wait, startup.check])
    }

    fn inspector_startup_pending(
        &self,
        stop: &dyn RuntimeStop,
        agent: VirtualAddress,
    ) -> Result<bool, Arc<str>> {
        native_inspector::startup_pending(
            self.native_inspector.as_ref().map_err(Clone::clone)?,
            stop,
            agent,
        )
    }

    fn inspector_agent(
        &self,
        stop: &dyn RuntimeStop,
    ) -> Result<Option<(VirtualAddress, Arc<str>)>, Arc<str>> {
        native_inspector::server(
            self.native_inspector.as_ref().map_err(Clone::clone)?,
            stop,
            self.string_abi,
        )
        .map(|server| server.map(|server| (server.agent, server.target)))
    }

    fn inspector_threads(
        &self,
        stop: &dyn RuntimeStop,
        id: i64,
    ) -> Result<Vec<ThreadId>, Arc<str>> {
        let current = (self.statics.isolate.as_ref())
            .ok_or("the module names no current isolate")?
            .as_ref()
            .map_err(Arc::clone)?;
        let mut held = (stop.threads().into_iter())
            .filter_map(|thread| Some((thread, current_isolate(stop, thread, *current).ok()?)))
            .filter(|&(_, isolate)| isolate != 0)
            .collect::<Vec<_>>();

        let isolates = held.iter().map(|&(_, isolate)| isolate).collect();
        let mut place =
            (self.inspector_id.lock()).unwrap_or_else(std::sync::PoisonError::into_inner);
        let named = native_inspector::isolate(stop, &isolates, id, &mut place);
        drop(place);
        held.retain(|&(_, isolate)| Some(isolate) == named);
        Ok(held.into_iter().map(|(thread, _)| thread).collect())
    }

    fn inspector_message_matches(
        &self,
        stop: &dyn RuntimeStop,
        view: VirtualAddress,
        expected: &[u8],
    ) -> Result<bool, Arc<str>> {
        native_inspector::message_matches(stop, view, expected)
    }

    fn inspector_message_received(&self) -> Option<ImageAddress> {
        self.inspector_received
    }

    fn inspector_received_matches(
        &self,
        stop: &dyn RuntimeStop,
        message: VirtualAddress,
        expected: &[u8],
    ) -> Result<bool, Arc<str>> {
        native_inspector::received_matches(stop, message, expected, self.string_abi)
    }

    fn inspector_endpoint(
        &self,
        stop: &dyn RuntimeStop,
    ) -> Result<Option<(std::net::SocketAddr, Arc<str>)>, Arc<str>> {
        native_inspector::endpoint(
            self.native_inspector.as_ref().map_err(Clone::clone)?,
            stop,
            self.string_abi,
        )
    }
}

impl InterpretedRuntime for NodeRuntime {
    fn resolve_breakpoint(
        &self,
        _stop: &dyn RuntimeStop,
        spec: &microscope_core::BreakpointSpec,
    ) -> Option<Result<Vec<microscope_core::ManagedPlace>, Arc<str>>> {
        let (path, line) = match spec {
            microscope_core::BreakpointSpec::Source { path, line } => (path, line),
            microscope_core::BreakpointSpec::Function(name)
                if let Some(name) = name.strip_prefix("js:")
                    && !name.starts_with(':') =>
            {
                return Some(function_place(name));
            }
            _ => return None,
        };
        if !path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| SCRIPT_EXTENSIONS.contains(&extension))
        {
            return None;
        }

        let path = path
            .components()
            .filter(|component| *component != std::path::Component::CurDir)
            .collect::<std::path::PathBuf>();
        let Some(path) = path.to_str() else {
            return Some(Err("the script's path is not UTF-8".into()));
        };
        let Ok(line) = u32::try_from(line.get()) else {
            return Some(Err("the script's line exceeds 32 bits".into()));
        };
        Some(Ok(vec![microscope_core::ManagedPlace::Line {
            path: path.into(),
            line,
        }]))
    }

    fn interpreted_language(&self) -> microscope_core::SourceLanguage {
        microscope_core::SourceLanguage::JavaScript
    }

    fn interpreted_locals(
        &self,
        stop: &dyn RuntimeStop,
        frame: InterpretedFrameRef,
        budget: &mut InspectionBudget,
    ) -> Result<Vec<InterpretedLocal>, Arc<str>> {
        let variables = self.reading(stop, budget, |reader| variables::variables(reader, frame))?;
        let mut slot = |word| {
            // A value too large to read leaves the limits to the other variables.
            let mut spent = budget.clone();
            let read = self.reading(stop, &mut spent, |reader| {
                let handle = match present::Handle::from_slot(reader, word) {
                    Ok(handle) => handle.handle(),
                    Err(problem) => return Ok(InterpretedSlot::Unreadable(problem)),
                };
                Ok(present::value(reader, handle, &self.writer))
            });
            if spent.exhaustion().is_none() {
                *budget = spent;
            }
            read
        };
        variables
            .into_iter()
            .map(|variable| {
                Ok(InterpretedLocal {
                    name: variable.name.into(),
                    kind: variable.kind.shown(),
                    unnamed: match &variable.kind {
                        variables::Kind::Register { unnamed, .. } => {
                            Some(unnamed.clone().unwrap_or_else(|| variables::UNNAMED.into()))
                        }
                        _ => None,
                    },
                    slot: match variable.word {
                        Ok(word) => slot(word)?,
                        Err(problem) if *problem == *variables::UNINITIALIZED => {
                            InterpretedSlot::Unbound
                        }
                        Err(problem) => InterpretedSlot::Unreadable(problem),
                    },
                })
            })
            .collect()
    }

    fn interpreted_children(
        &self,
        stop: &dyn RuntimeStop,
        (object, _part): (InterpretedHandle, &[u64]),
        range: std::ops::Range<u64>,
        budget: &mut InspectionBudget,
    ) -> Result<Vec<InterpretedChild>, Arc<str>> {
        let writer = &self.writer;
        self.reading(stop, budget, |reader| {
            present::children(reader, object, range, writer)
        })
    }

    fn interpreted_name(
        &self,
        stop: &dyn RuntimeStop,
        frame: InterpretedFrameRef,
        name: &str,
        budget: &mut InspectionBudget,
    ) -> Result<Option<InterpretedName>, InterpretedFailure> {
        self.expression(stop, budget, |reader| {
            Ok(access::bind(reader, frame, name)?.map(|bound| match bound {
                access::Bound::Variable(index) => InterpretedName::Variable(index),
                access::Bound::Value(handle) => InterpretedName::Object(handle),
            }))
        })
    }

    fn interpreted_variable(
        &self,
        stop: &dyn RuntimeStop,
        frame: InterpretedFrameRef,
        slot: u32,
        budget: &mut InspectionBudget,
    ) -> Result<InterpretedHandle, InterpretedFailure> {
        self.expression(stop, budget, |reader| access::variable(reader, frame, slot))
    }

    fn assigned_binding(
        &self,
        stop: &dyn RuntimeStop,
        frame: InterpretedFrameRef,
        slot: u32,
        budget: &mut InspectionBudget,
    ) -> Result<AssignedBinding, InterpretedFailure> {
        use variables::Kind;
        let found = self.expression(stop, budget, |reader| {
            variables::variables(reader, frame)?
                .into_iter()
                .nth(usize::try_from(slot).unwrap_or(usize::MAX))
                .ok_or_else(|| "the frame no longer has the variable".into())
        })?;
        let refused = |reason: &str| {
            InterpretedFailure::Refused(
                microscope_core::ExpressionErrorKind::Assignment,
                format!("{} {reason}", found.name).into(),
            )
        };
        if let Err(problem) = &found.word
            && **problem == *variables::WITH_CONTEXT
        {
            return Err(refused(
                "is found through a `with` statement's object, which V8 does not assign",
            ));
        }
        let mut refusable = None;
        let reach = match &found.kind {
            Kind::Argument(_) | Kind::Named(_) | Kind::Local => BindingReach::Frame,
            Kind::Optimized => {
                refusable = Some(
                    "V8 assigns no variable optimized code keeps, only one a context holds".into(),
                );
                BindingReach::Frame
            }
            Kind::Captured => BindingReach::Enclosing,
            Kind::Module => BindingReach::Script,
            Kind::Receiver => return Err(refused("cannot be given a value in JavaScript")),
            Kind::Register { .. } => {
                return Err(refused(
                    "is a register V8 names no variable, which its debugger does not assign",
                ));
            }
            Kind::Global => return Err(refused("is the global object, which is not assigned")),
        };
        Ok(AssignedBinding {
            name: found.name.into(),
            reach,
            refusable,
        })
    }

    fn interpreted_watch(
        &self,
        stop: &dyn RuntimeStop,
        frame: InterpretedFrameRef,
        slot: u32,
        budget: &mut InspectionBudget,
    ) -> Result<InterpretedWatch, InterpretedFailure> {
        let refused = |reason: Arc<str>| {
            InterpretedFailure::Refused(microscope_core::ExpressionErrorKind::Unsupported, reason)
        };
        if self.collector.is_none() || self.replacers.len() != ON_STACK_REPLACEMENT.len() {
            return Err(refused(
                "this build of Node does not name V8's collector and on-stack replacement, \
                 which a watch of a JavaScript variable follows"
                    .into(),
            ));
        }
        self.expression(stop, budget, |reader| watches::watch(reader, frame, slot))?
            .map_err(refused)
    }

    fn interpreted_frame_runs(
        &self,
        stop: &dyn RuntimeStop,
        thread: ThreadId,
        frame: VirtualAddress,
        code: VirtualAddress,
        watched: VirtualAddress,
    ) -> Result<bool, Arc<str>> {
        let _ = thread;
        let mut budget = InspectionBudget::new(microscope_core::InspectionLimits::default());
        self.reading(stop, &mut budget, |reader| {
            watches::runs(reader, frame.get(), code.get(), watched.get())
        })
    }

    fn interpreted_watched(&self, bits: u64) -> Result<Option<InterpretedHandle>, Arc<str>> {
        Ok(Some(present::Handle::Tagged(bits).handle()))
    }

    fn interpreted_step(
        &self,
        stop: &dyn RuntimeStop,
        object: InterpretedHandle,
        taken: InterpretedStep<'_>,
        budget: &mut InspectionBudget,
    ) -> Result<InterpretedHandle, InterpretedFailure> {
        let found = self.expression(stop, budget, |reader| match taken {
            InterpretedStep::Attribute(name) => access::member(reader, object, name),
            InterpretedStep::Item(key) => access::item(reader, object, key),
        })?;
        found.ok_or_else(|| {
            InterpretedFailure::Refused(
                microscope_core::ExpressionErrorKind::MissingKey,
                "the value has no such property".into(),
            )
        })
    }

    fn interpreted_operand(
        &self,
        stop: &dyn RuntimeStop,
        object: InterpretedHandle,
        budget: &mut InspectionBudget,
    ) -> Result<InterpretedOperand, InterpretedFailure> {
        let writer = &self.writer;
        self.expression(stop, budget, |reader| {
            access::operand(reader, object, writer)
        })
    }

    fn interpreted_length(
        &self,
        stop: &dyn RuntimeStop,
        object: InterpretedHandle,
        budget: &mut InspectionBudget,
    ) -> Result<u64, InterpretedFailure> {
        self.expression(stop, budget, |reader| access::length(reader, object))
    }

    fn interpreted_lineage(
        &self,
        stop: &dyn RuntimeStop,
        class: InterpretedHandle,
        budget: &mut InspectionBudget,
    ) -> Result<Vec<microscope_core::TypeIdentity>, InterpretedFailure> {
        self.expression(stop, budget, |reader| lineage::lineage(reader, class))
    }

    fn interpreted_address(&self, handle: InterpretedHandle) -> Option<VirtualAddress> {
        match present::Handle::of(handle) {
            present::Handle::Double(address) => Some(VirtualAddress::new(address)),
            present::Handle::Tagged(word) => {
                let layout = self.reading.as_ref().ok()?;
                let mask = layout.constant(crate::layout::Constant::HeapObjectTagMask)?;
                let tag = layout.constant(crate::layout::Constant::HeapObjectTag)?;
                (word & mask.cast_unsigned() == tag.cast_unsigned())
                    .then(|| VirtualAddress::new(word - tag.cast_unsigned()))
            }
        }
    }

    fn interpreted_handle(
        &self,
        stop: &dyn RuntimeStop,
        address: VirtualAddress,
        budget: &mut InspectionBudget,
    ) -> Result<InterpretedHandle, InterpretedFailure> {
        self.expression(stop, budget, |reader| {
            let word = reader.word(address.get())?;
            if reader.smi(word)?.is_none() && reader.object(word)?.is_none() {
                return Err(format!("{address} holds no JavaScript value").into());
            }
            Ok(present::Handle::Tagged(word).handle())
        })
    }

    fn object_types(&self) -> Option<ObjectTypes> {
        Some(ObjectTypes {
            native: "napi_value__",
            cast: "js",
        })
    }

    fn interpreted_value(
        &self,
        stop: &dyn RuntimeStop,
        object: InterpretedHandle,
        budget: &mut InspectionBudget,
    ) -> InterpretedSlot {
        let writer = &self.writer;
        self.reading(stop, budget, |reader| {
            Ok(present::value(reader, object, writer))
        })
        .unwrap_or_else(InterpretedSlot::Unreadable)
    }
}
