//! `CPython` runtime model for stack unwinding, value inspection, `asyncio` tasks, and execution control.
//!
//! Reads interpreter state out-of-process using versioned struct layouts, and pairs that with an
//! in-process `sys.monitoring` agent for breakpoints, stepping, exceptions, and variable assignment.

mod agent;
mod asyncio;
mod code;
mod control;
mod exceptions;
mod expressions;
mod frames;
mod gil;
mod hook;
mod injection;
mod instances;
mod library;
mod linetable;
mod numpy;
mod objects;
mod text;
mod threads;
mod values;

pub use agent::{
    BOOTSTRAP_DIRECTORY_PREFIX, SCRIPT_DIRECTORY_PREFIX, bootstrap as agent_bootstrap,
    is_agent_filename, is_script_filename, script as agent_script, script_name,
};
pub use exceptions::EXCEPTION_FILTERS;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use super::{
    Crossing, Driven, DynamicValue, InterpretedChild, InterpretedFailure, InterpretedFrame,
    InterpretedFrameRef, InterpretedHandle, InterpretedLocal, InterpretedName, InterpretedOperand,
    InterpretedSlot, InterpretedStacks, InterpretedStep, InterpretedThread, InterpretedWatch,
    Partial, RuntimeException, RuntimeHook, RuntimeImage, RuntimeModel, RuntimeSignals,
    RuntimeStop, SampledFrame, StartedTask, StopMemory, StoredValue, TaskContext, TaskPage,
    TaskRef, TaskStarter, ThreadActivity, ThreadLabels, Unbound, WalkedThread,
};
use microscope_core::demangle::split_from;
use microscope_core::inspection::InspectionBudget;
use microscope_core::{
    AddressRange, CodeRole, ImageAddress, StackFrame, StackSegment, ThreadId, VirtualAddress,
};
use microscope_debuginfo::image::python::{
    EVALUATION_LOOP, Field, PyVersion, PythonLayout, TAIL_CALL_PREFIX,
};
use microscope_debuginfo::unwind::RegisterFile;

pub(super) const fn address(object: InterpretedHandle) -> VirtualAddress {
    VirtualAddress::new(object.get())
}

pub(super) const fn handle(object: VirtualAddress) -> InterpretedHandle {
    InterpretedHandle::new(object.get())
}

/// Zero-DWARF CPython frame resolver built from `.PyRuntime` and `PyCode_Type` symbols.
///
/// Allows `output_drained` to read transient `PyCodeObject`s before GC frees them while
/// `libpython` DWARF debuginfo is still loading.
#[derive(Debug)]
pub struct EarlyPythonNaming {
    layout: PythonLayout,
    code_type: ImageAddress,
    code: Mutex<code::CodeTable>,
}

impl EarlyPythonNaming {
    #[must_use]
    pub fn new(
        runtime: &microscope_debuginfo::image::python::PythonRuntime,
        code_type: Option<ImageAddress>,
    ) -> Option<Self> {
        Some(Self {
            layout: runtime.layout.as_ref().ok()?.clone(),
            code_type: code_type?,
            code: Mutex::default(),
        })
    }

    pub fn sampled_frames(
        &self,
        stop: &dyn RuntimeStop,
        frames: &[SampledFrame],
    ) -> (Vec<InterpretedFrame>, Option<Arc<str>>) {
        let Some(code_type) = stop.load_bias().load(self.code_type) else {
            return (
                Vec::new(),
                Some("CPython's code type lies outside the process".into()),
            );
        };
        frames::Walk {
            reader: objects::Reader {
                stop,
                layout: &self.layout,
                charge: None,
                blocks: None,
            },
            code: &mut self
                .code
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            code_type,
        }
        .sampled(frames)
    }
}

pub fn detect(
    image: &Arc<dyn RuntimeImage + Send + Sync>,
) -> Option<Result<Arc<dyn RuntimeModel>, Unbound>> {
    let runtime = image.python()?;
    let free_threaded = runtime.free_threaded();
    let reading = runtime
        .layout
        .and_then(|layout| {
            let code_type = image.symbol("PyCode_Type").ok_or_else(|| -> Arc<str> {
                format!("CPython {} names no PyCode_Type", runtime.version).into()
            })?;
            Ok(Reading {
                runtime: runtime.runtime,
                layout,
                code_type: code_type.address,
                types: types(image.as_ref(), runtime.version),
                secret: image.symbol("_Py_HashSecret").map(|symbol| symbol.address),
                code: Mutex::default(),
                pages: Mutex::default(),
            })
        })
        .map_err(|reason| format!("the Python frames cannot be read: {reason}").into());

    Some(Ok(Arc::new(PythonRuntime {
        version: runtime.version,
        reading,
        free_threaded,
        entries: entries(image.as_ref()),
        evaluation: evaluation(image.as_ref()),
    })))
}

fn entries(image: &(dyn RuntimeImage + Send + Sync)) -> Vec<ImageAddress> {
    let mut entries = [
        format!("{TAIL_CALL_PREFIX}start_frame"),
        EVALUATION_LOOP.to_owned(),
        "_PyFunction_Vectorcall".to_owned(),
        "PyEval_EvalCode".to_owned(),
    ]
    .iter()
    .filter_map(|name| image.symbol(name))
    .map(|symbol| symbol.address)
    .collect::<Vec<_>>();
    entries.sort_unstable();
    entries.dedup();

    entries
}

fn evaluation(image: &(dyn RuntimeImage + Send + Sync)) -> Vec<AddressRange<ImageAddress>> {
    [
        EVALUATION_LOOP.to_owned(),
        format!("{EVALUATION_LOOP}.cold"),
    ]
    .iter()
    .filter_map(|name| image.symbol(name))
    .chain(image.functions_starting(TAIL_CALL_PREFIX))
    .filter_map(|symbol| {
        Some(AddressRange {
            start: symbol.address,
            end: symbol.address.checked_add(symbol.size?)?,
        })
    })
    .collect()
}

const LIVE_BLOCK: usize = 4096;

const LIVE_READS: usize = 8;

const TYPES: [&str; 23] = [
    "_PyNone_Type",
    "PyBool_Type",
    "PyLong_Type",
    "PyFloat_Type",
    "PyUnicode_Type",
    "PyBytes_Type",
    "PyList_Type",
    "PyTuple_Type",
    "PyDict_Type",
    "PySet_Type",
    "PyFrozenSet_Type",
    "PyCell_Type",
    "PyModule_Type",
    "PyFunction_Type",
    "PyCFunction_Type",
    "PyCoro_Type",
    "PyGen_Type",
    "PyCode_Type",
    "PyType_Type",
    "PyMemberDescr_Type",
    "PyWrapperDescr_Type",
    "PyMethodDescr_Type",
    "PyObject_GenericGetAttr",
];

fn types(
    image: &dyn RuntimeImage,
    version: PyVersion,
) -> Result<[ImageAddress; TYPES.len()], Arc<str>> {
    let names = TYPES;
    let mut types = [ImageAddress::new(0); TYPES.len()];

    for (ty, name) in types.iter_mut().zip(names) {
        *ty = image
            .symbol(name)
            .ok_or_else(|| format!("CPython {version} names no {name}"))?
            .address;
    }

    Ok(types)
}

#[derive(Debug)]
struct PythonRuntime {
    version: PyVersion,

    reading: Result<Reading, Arc<str>>,
    free_threaded: bool,
    entries: Vec<ImageAddress>,
    evaluation: Vec<AddressRange<ImageAddress>>,
}

impl PythonRuntime {
    fn reading(&self) -> Result<&Reading, Arc<str>> {
        self.reading.as_ref().map_err(Arc::clone)
    }

    fn expressions(&self) -> Result<&Reading, InterpretedFailure> {
        self.reading().map_err(|reason| {
            InterpretedFailure::Unavailable(
                microscope_core::VariableUnavailableReason::Interpreted(reason),
            )
        })
    }
}

#[derive(Debug)]
struct Reading {
    runtime: AddressRange<ImageAddress>,
    layout: PythonLayout,
    code_type: ImageAddress,

    types: Result<[ImageAddress; TYPES.len()], Arc<str>>,

    secret: Option<ImageAddress>,
    code: Mutex<code::CodeTable>,

    pages: Mutex<Vec<u64>>,
}

impl Reading {
    fn values<R>(
        &self,
        stop: &dyn RuntimeStop,
        budget: &mut InspectionBudget,
        read: impl FnOnce(&values::Values<'_, '_>, &mut code::CodeTable) -> Result<R, Arc<str>>,
    ) -> Result<R, Arc<str>> {
        self.read_values(stop, Some(budget), read)
    }

    fn read_values<R>(
        &self,
        stop: &dyn RuntimeStop,
        budget: Option<&mut InspectionBudget>,
        read: impl FnOnce(&values::Values<'_, '_>, &mut code::CodeTable) -> Result<R, Arc<str>>,
    ) -> Result<R, Arc<str>> {
        let symbols = self.types.as_ref().map_err(Arc::clone)?;
        let bias = stop.load_bias();
        let loaded = |symbol: ImageAddress| {
            bias.load(symbol)
                .ok_or_else(|| Arc::from("CPython's types lie outside the process"))
        };
        let [
            none,
            bool,
            int,
            float,
            str,
            bytes,
            list,
            tuple,
            dict,
            set,
            frozenset,
            cell,
            module,
            function,
            builtin,
            coroutine,
            generator,
            code,
            class,
            member,
            wrapper,
            method,
            generic_getattr,
        ] = symbols.map(loaded);
        let types = values::Types {
            none: none?,
            bool: bool?,
            int: int?,
            float: float?,
            str: str?,
            bytes: bytes?,
            list: list?,
            tuple: tuple?,
            dict: dict?,
            set: set?,
            frozenset: frozenset?,
            cell: cell?,
            module: module?,
            function: function?,
            builtin: builtin?,
            coroutine: coroutine?,
            generator: generator?,
            code: code?,
            class: class?,
            member: member?,
            wrapper: wrapper?,
            method: method?,
            generic_getattr: generic_getattr?,
        };
        let runtime = loaded(self.runtime.start)?;

        let charged = budget.is_some();
        let mut unpaid = InspectionBudget::new(microscope_core::InspectionLimits::default());
        let budget = values::Budget::new(budget.unwrap_or(&mut unpaid));

        let read_now = StopMemory::default();
        let values = values::Values {
            reader: objects::Reader {
                stop,
                layout: &self.layout,
                charge: charged.then_some(&budget as &dyn objects::Charge),
                blocks: Some(stop.memory().unwrap_or(&read_now)),
            },
            types,
            budget: &budget,
            secret: self.secret.and_then(|secret| bias.load(secret)),
            hashing: std::cell::Cell::new(None),
            runtime,
            classes: std::cell::RefCell::default(),
        };

        let mut table = self
            .code
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        read(&values, &mut table)
    }

    fn interpreted<R>(
        &self,
        stop: &dyn RuntimeStop,
        budget: &mut InspectionBudget,
        read: impl FnOnce(
            &values::Values<'_, '_>,
            &mut code::CodeTable,
        ) -> Result<R, InterpretedFailure>,
    ) -> Result<R, InterpretedFailure> {
        self.values(stop, budget, |values, table| Ok(read(values, table)))
            .map_err(|problem| {
                InterpretedFailure::Unavailable(
                    microscope_core::VariableUnavailableReason::Interpreted(problem),
                )
            })?
    }

    fn interpreted_frame<R>(
        &self,
        stop: &dyn RuntimeStop,
        frame: VirtualAddress,
        budget: &mut InspectionBudget,
        read: impl FnOnce(
            &values::Values<'_, '_>,
            &code::CodeTable,
            (VirtualAddress, code::CodeId),
            &objects::Record<'_>,
        ) -> Result<R, InterpretedFailure>,
    ) -> Result<R, InterpretedFailure> {
        let code_type = stop.load_bias().load(self.code_type).ok_or_else(|| {
            InterpretedFailure::Unavailable(
                microscope_core::VariableUnavailableReason::Interpreted(
                    "CPython's code type lies outside the process".into(),
                ),
            )
        })?;

        self.interpreted(stop, budget, |values, table| {
            let record = values
                .reader
                .record(frame, Field::FrameSize)
                .map_err(|problem| values.unavailable(problem))?;
            let code = frames::Walk {
                reader: values.reader,
                code: table,
                code_type,
            }
            .code_of(&record)
            .map_err(|problem| values.unavailable(problem))?;

            read(values, table, code, &record)
        })
    }

    fn asyncio<R>(
        &self,
        stop: &dyn RuntimeStop,
        read: impl FnOnce(
            &values::Values<'_, '_>,
            &mut frames::Walk<'_, '_>,
            &[threads::ThreadState],
            Vec<Arc<str>>,
        ) -> R,
    ) -> Result<R, Arc<str>> {
        let code_type = stop
            .load_bias()
            .load(self.code_type)
            .ok_or_else(|| Arc::from("CPython's code type lies outside the process"))?;
        self.read_values(stop, None, |values, table| {
            let (states, gaps) = threads::thread_states(&values.reader, values.runtime)?;
            let mut walk = frames::Walk {
                reader: values.reader,
                code: table,
                code_type,
            };
            Ok(read(values, &mut walk, &states, gaps))
        })
    }

    /// Walks Python stacks, retrying live reads against a running process with page prefetching
    /// so partially-read or torn thread stacks can converge on a complete snapshot.
    fn stacks(&self, stop: &dyn RuntimeStop, version: PyVersion) -> Partial<InterpretedStacks> {
        if !stop.runs() {
            return self.stacks_from(stop, version, None, None);
        }

        let lock_pages = || {
            self.pages
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        let mut gaps = None;
        let mut kept = BTreeMap::new();
        let mut unread = BTreeMap::new();
        for _ in 0..LIVE_READS {
            let now = StopMemory::with_block(LIVE_BLOCK);
            let pages = lock_pages().clone();
            now.prefetch(&pages, |reads| stop.read_each(reads));
            let mut missed = Vec::new();
            let walked = self.stacks_from(stop, version, Some(&now), Some(&mut missed));
            *lock_pages() = now.used_blocks();

            let stacks = &walked.value;
            for thread in &stacks.threads {
                let key = (thread.thread, thread.interpreter);
                let whole = stacks.whole(thread);
                if kept.get(&key).is_none_or(|(was, _, _)| !was && whole) {
                    unread.remove(&key);
                    let frames = stacks.frames_of(thread).to_vec();
                    kept.insert(key, (whole, thread.clone(), frames));
                }
            }
            for (key, problem) in missed {
                if !kept.contains_key(&key) {
                    unread.entry(key).or_insert(problem);
                }
            }
            gaps.get_or_insert(walked.gaps);

            if unread.is_empty() && kept.values().all(|(whole, _, _)| *whole) {
                break;
            }
        }
        debug_assert!(
            unread.keys().all(|key| !kept.contains_key(key)),
            "threads {:?} are both kept and unread",
            unread
                .keys()
                .filter(|key| kept.contains_key(key))
                .collect::<Vec<_>>()
        );

        let mut stacks = InterpretedStacks::default();
        for (_, thread, frames) in kept.into_values() {
            let start = stacks.frames.len();
            stacks.frames.extend(frames);
            stacks.threads.push(InterpretedThread {
                frames: start..stacks.frames.len(),
                ..thread
            });
        }
        stacks.check_invariants();

        let mut gaps = gaps.unwrap_or_default();
        gaps.extend(unread.into_values());
        Partial {
            value: stacks,
            gaps,
        }
    }

    fn stacks_from(
        &self,
        stop: &dyn RuntimeStop,
        version: PyVersion,
        blocks: Option<&StopMemory>,
        unread: Option<&mut Vec<(ThreadKey, Arc<str>)>>,
    ) -> Partial<InterpretedStacks> {
        let mut stacks = InterpretedStacks::default();
        let mut gaps = Vec::new();
        let reader = objects::Reader {
            stop,
            layout: &self.layout,
            charge: None,
            blocks,
        };

        let bias = stop.load_bias();
        let (Some(runtime), Some(code_type)) =
            (bias.load(self.runtime.start), bias.load(self.code_type))
        else {
            gaps.push("CPython's runtime state lies outside the process".into());
            return Partial {
                value: stacks,
                gaps,
            };
        };

        let mut states = match threads::thread_states(&reader, runtime) {
            Ok((states, problems)) => {
                gaps.extend(problems);
                states
            }
            Err(problem) => {
                gaps.push(format!("CPython {version}'s threads cannot be read: {problem}").into());
                Vec::new()
            }
        };

        let threads = match threads::ThreadIds::new(stop) {
            Ok(threads) => threads,
            Err(problem) => {
                gaps.push(problem);
                return Partial {
                    value: stacks,
                    gaps,
                };
            }
        };
        states.sort_by_cached_key(|state| (threads.lookup(state.native).ok(), state.interpreter));
        walk_threads(
            &mut frames::Walk {
                reader,
                code: &mut self
                    .code
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                code_type,
            },
            &states,
            &threads,
            &mut stacks,
            &mut gaps,
            unread,
        );
        stacks.check_invariants();

        Partial {
            value: stacks,
            gaps,
        }
    }
}

impl Reading {
    fn walked_threads(
        &self,
        stop: &dyn RuntimeStop,
        version: PyVersion,
    ) -> Partial<Vec<WalkedThread>> {
        let reader = objects::Reader {
            stop,
            layout: &self.layout,
            charge: None,
            blocks: None,
        };

        let Some(runtime) = stop.load_bias().load(self.runtime.start) else {
            return Partial {
                value: Vec::new(),
                gaps: vec!["CPython's runtime state lies outside the process".into()],
            };
        };

        match threads::thread_states(&reader, runtime) {
            Ok((states, gaps)) => Partial {
                value: states
                    .iter()
                    .map(|state| WalkedThread {
                        native: state.native,
                        state: state.address,
                    })
                    .collect(),
                gaps,
            },
            Err(problem) => Partial {
                value: Vec::new(),
                gaps: vec![format!("CPython {version}'s threads cannot be read: {problem}").into()],
            },
        }
    }

    fn sampled_frames(
        &self,
        stop: &dyn RuntimeStop,
        frames: &[SampledFrame],
    ) -> (Vec<InterpretedFrame>, Option<Arc<str>>) {
        let Some(code_type) = stop.load_bias().load(self.code_type) else {
            return (
                Vec::new(),
                Some("CPython's code type lies outside the process".into()),
            );
        };

        frames::Walk {
            reader: objects::Reader {
                stop,
                layout: &self.layout,
                charge: None,
                blocks: None,
            },
            code: &mut self
                .code
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            code_type,
        }
        .sampled(frames)
    }

    fn thread_labels(
        &self,
        stop: &dyn RuntimeStop,
        version: PyVersion,
    ) -> Partial<Vec<ThreadLabels>> {
        let mut labels = Vec::new();
        let mut gaps = Vec::new();
        let reader = objects::Reader {
            stop,
            layout: &self.layout,
            charge: None,
            blocks: None,
        };

        let Some(runtime) = stop.load_bias().load(self.runtime.start) else {
            gaps.push("CPython's runtime state lies outside the process".into());
            return Partial {
                value: labels,
                gaps,
            };
        };

        let states = match threads::thread_states(&reader, runtime) {
            Ok((states, problems)) => {
                gaps.extend(problems);
                states
            }
            Err(problem) => {
                gaps.push(format!("CPython {version}'s threads cannot be read: {problem}").into());
                return Partial {
                    value: labels,
                    gaps,
                };
            }
        };

        let mut threads = None;
        let mut mapping_gap = false;
        let key: Arc<str> = "gil".into();

        for (state, gil) in states.iter().zip(gil::gil_states(&reader, &states)) {
            let value = match gil {
                Ok(gil) => match gil.and_then(gil::Gil::label) {
                    Some(value) => value,
                    None => continue,
                },
                Err(problem) => {
                    gaps.push(
                        format!(
                            "Python native thread {}'s hold on the GIL cannot be read: {problem}",
                            state.native
                        )
                        .into(),
                    );
                    continue;
                }
            };
            match threads.get_or_insert_with(|| threads::ThreadIds::new(stop)) {
                Ok(threads) => match threads.resolve(state.native) {
                    Ok(thread) => labels.push(ThreadLabels {
                        thread,
                        labels: vec![(Arc::clone(&key), value.into())],
                    }),
                    Err(problem) => gaps.push(problem),
                },
                Err(problem) if !mapping_gap => {
                    gaps.push(Arc::clone(problem));
                    mapping_gap = true;
                }
                Err(_) => {}
            }
        }

        labels.sort_by_key(|labels| labels.thread);
        Partial {
            value: labels,
            gaps,
        }
    }
}

type ThreadKey = (ThreadId, i64);

fn walk_threads(
    walk: &mut frames::Walk<'_, '_>,
    states: &[threads::ThreadState],
    threads: &threads::ThreadIds,
    stacks: &mut InterpretedStacks,
    gaps: &mut Vec<Arc<str>>,
    mut unread: Option<&mut Vec<(ThreadKey, Arc<str>)>>,
) {
    for state in states.iter().filter(|state| state.frame.is_some()) {
        let thread = match threads.resolve(state.native) {
            Ok(thread) => thread,
            Err(problem) => {
                gaps.push(problem);
                continue;
            }
        };

        let (frames, end) = walk.thread(state);
        if frames.is_empty() {
            match (unread.as_deref_mut(), end) {
                (Some(unread), Some(end)) => unread.push(((thread, state.interpreter), end)),
                (None, end) => gaps.extend(end),
                (Some(_), None) => {}
            }
            continue;
        }

        let first = stacks.frames.len();
        stacks.frames.extend(frames);
        stacks.threads.push(InterpretedThread {
            thread,
            interpreter: state.interpreter,
            frames: first..stacks.frames.len(),
            end,
        });
    }
}

impl RuntimeModel for PythonRuntime {
    fn agent(&self) -> Option<&dyn super::RuntimeAgent> {
        Some(self)
    }

    fn resolve_breakpoint(
        &self,
        _stop: &dyn RuntimeStop,
        spec: &microscope_core::BreakpointSpec,
    ) -> Option<Result<Vec<microscope_core::ManagedPlace>, Arc<str>>> {
        let place = match spec {
            microscope_core::BreakpointSpec::Source { path, line }
                if path.extension().is_some_and(|extension| extension == "py") =>
            {
                let path = path
                    .components()
                    .filter(|component| *component != std::path::Component::CurDir)
                    .collect::<std::path::PathBuf>();
                let Some(path) = path.to_str() else {
                    return Some(Err("the Python source path is not UTF-8".into()));
                };
                let Ok(line) = u32::try_from(line.get()) else {
                    return Some(Err("the Python source line exceeds 32 bits".into()));
                };
                microscope_core::ManagedPlace::Line {
                    path: path.into(),
                    line,
                }
            }
            microscope_core::BreakpointSpec::Function(name)
                if let Some(name) = name.strip_prefix("py:")
                    && !name.starts_with(':') =>
            {
                if name.is_empty() {
                    return Some(Err(
                        "a Python function breakpoint needs a function name".into()
                    ));
                }
                microscope_core::ManagedPlace::Function { name: name.into() }
            }
            _ => return None,
        };
        Some(Ok(vec![place]))
    }

    fn breakpoint_problem(&self, spec: &microscope_core::BreakpointSpec) -> Option<Arc<str>> {
        let is_python = match spec {
            microscope_core::BreakpointSpec::Source { path, .. } => {
                path.extension().is_some_and(|extension| extension == "py")
            }
            microscope_core::BreakpointSpec::Function(name) => name
                .strip_prefix("py:")
                .is_some_and(|rest| !rest.starts_with(':')),
            _ => false,
        };
        is_python
            .then(|| self.reading.as_ref().err().cloned())
            .flatten()
    }

    fn internal_hooks(&self) -> &[super::HookPlace] {
        &[super::HookPlace::Companion(hook::SYMBOL)]
    }

    fn hook_event(
        &self,
        stop: &dyn RuntimeStop,
        hook: super::HookPlace,
        registers: &RegisterFile,
    ) -> Result<super::HookEvent, Arc<str>> {
        if matches!(hook, super::HookPlace::Own(address) if self.entries.contains(&address)) {
            return Ok(super::HookEvent::AgentEntry);
        }
        if hook != super::HookPlace::Companion(hook::SYMBOL) {
            return Err("not Python's agent hook".into());
        }
        let [first, second, third, ..] = microscope_debuginfo::unwind::ARGUMENTS;
        let argument = |register| {
            registers.get(register).ok_or_else(|| -> Arc<str> {
                format!("Python agent hook argument register {register} is unavailable").into()
            })
        };
        let report = agent::decode(argument(first)?, argument(second)?, argument(third)?)?;

        Ok(match report {
            agent::Report::Armed { generation } => super::HookEvent::Armed { generation },
            agent::Report::Failed {
                generation,
                failure,
            } => super::HookEvent::AgentFailed {
                generation,
                description: format!(
                    "Python agent generation {generation}: {}",
                    failure.description()
                )
                .into(),
            },
            agent::Report::Breakpoint { number } => super::HookEvent::Breakpoint {
                numbers: vec![number - 1],
            },
            agent::Report::Breakpoints { count, address } => {
                let mut bytes = vec![0; count * 8];
                if !stop.read(microscope_core::VirtualAddress::new(address), &mut bytes) {
                    return Err(format!(
                        "the Python agent's {count} breakpoint hits at {address:#x} are unreadable"
                    )
                    .into());
                }
                let numbers = bytes
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|word| u64::from_le_bytes(*word).checked_sub(1))
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(|| {
                        Arc::<str>::from("the Python agent reported breakpoint hit zero")
                    })?;

                super::HookEvent::Breakpoint { numbers }
            }
            agent::Report::StepEnded { number } => {
                super::HookEvent::StepEnded { number: number - 1 }
            }
            agent::Report::StepLost { number, reason } => super::HookEvent::StepIncomplete {
                number: number - 1,
                description: reason.description().into(),
            },
            agent::Report::StepCalls { number, callable } => self
                .reading()?
                .native_callee(stop, microscope_core::VirtualAddress::new(callable))?
                .map_or(super::HookEvent::Continue, |target| {
                    super::HookEvent::StepCalls {
                        number: number - 1,
                        target,
                    }
                }),
            agent::Report::Assigned { number, failure } => super::HookEvent::Assigned {
                number: number - 1,
                failure: failure.map(|failure| failure.description().into()),
            },
            agent::Report::Exception { bit, address } => super::HookEvent::Exception {
                filter: exceptions::filter(bit)
                    .ok_or_else(|| Arc::<str>::from("invalid Python agent exception report"))?,
                report: exceptions::read(stop, address)?,
            },
        })
    }

    fn tasks(
        &self,
        stop: &dyn RuntimeStop,
        start: u64,
        limit: usize,
        _program_only: bool,
    ) -> Partial<TaskPage> {
        let _span = crate::span!("python tasks");
        let empty = |gaps| Partial {
            value: TaskPage {
                tasks: Vec::new(),
                next: None,
            },
            gaps,
        };
        let reading = match self.reading() {
            Ok(reading) if reading.layout.has(Field::TaskNode) => reading,
            Ok(_) => return empty(Vec::new()),
            Err(reason) => {
                return empty(vec![
                    format!("asyncio's tasks cannot be read: {reason}").into(),
                ]);
            }
        };

        let first = usize::try_from(start).unwrap_or(usize::MAX);
        let page = reading.asyncio(stop, |values, _, states, gaps| {
            let mut tasks = values.asyncio_tasks(states);
            tasks.gaps.splice(0..0, gaps);
            let page: Vec<_> = tasks
                .all
                .iter()
                .skip(first)
                .take(limit)
                .map(|&task| values.task(task, tasks.running.get(&task)))
                .collect();
            let end = first.saturating_add(page.len());

            Partial {
                value: TaskPage {
                    tasks: page,
                    next: (end < tasks.all.len()).then_some(end as u64),
                },
                gaps: tasks.gaps.clone(),
            }
        });

        page.unwrap_or_else(|problem| {
            empty(vec![
                format!("asyncio's tasks cannot be read: {problem}").into(),
            ])
        })
    }

    fn thread_activity(&self, stop: &dyn RuntimeStop, thread: ThreadId) -> ThreadActivity {
        let reading = match self.reading() {
            Ok(reading) if reading.layout.has(Field::ThreadAsyncioRunningTask) => reading,
            _ => return ThreadActivity::Outside,
        };

        let running = reading.read_values(stop, None, |values, _| {
            let ids = threads::ThreadIds::new(stop)?;
            let native = stop.target_thread_id(thread).ok_or_else(|| {
                Arc::<str>::from("the thread has no proven target-namespace identity")
            })?;
            if ids.resolve(native.get())? != thread {
                return Err(
                    "the thread's target-namespace identity does not map back to it".into(),
                );
            }
            let (states, gaps) = threads::thread_states(&values.reader, values.runtime)?;
            if !gaps.is_empty() {
                return Err(gaps
                    .iter()
                    .map(AsRef::as_ref)
                    .collect::<Vec<_>>()
                    .join("; ")
                    .into());
            }
            let mut running = None;
            for state in states.iter().filter(|state| state.native == native.get()) {
                if let Some(task) = values.running_task(state)? {
                    if running.is_some_and(|other| other != task) {
                        return Err(
                            "the thread's interpreter states report different running tasks".into(),
                        );
                    }
                    running = Some(task);
                }
            }

            Ok(running)
        });

        match running {
            Ok(Some(task)) => ThreadActivity::Task {
                number: task.get(),
                stack: StackSegment::Thread,
            },
            Ok(None) => ThreadActivity::Outside,
            Err(reason) => ThreadActivity::Unknown(reason),
        }
    }

    fn task_context(
        &self,
        stop: &dyn RuntimeStop,
        task: TaskRef,
    ) -> Result<Option<TaskContext>, Arc<str>> {
        let reading = self.reading()?;
        if !reading.layout.has(Field::TaskNode) {
            return Ok(None);
        }

        let object = VirtualAddress::new(task.number);
        reading.asyncio(stop, |values, walk, states, mut gaps| {
            if !values.is_listed_task(object)? {
                return Ok(None);
            }

            let running = values.running_tasks(states, &mut gaps);
            if let Some(thread) = running.get(&object) {
                return thread
                    .as_ref()
                    .map(|&thread| Some(TaskContext::OnThread(thread)))
                    .map_err(Arc::clone);
            }

            if !gaps.is_empty() {
                let gaps: Vec<&str> = gaps.iter().map(AsRef::as_ref).collect();
                return Err(gaps.join("; ").into());
            }

            let awaits = values.awaits(walk, object);

            Ok(Some(TaskContext::Interpreted {
                frames: awaits.frames.into(),
                end: awaits.end,
            }))
        })?
    }

    fn thread_stacks(
        &self,
        _stop: &dyn RuntimeStop,
        _thread: ThreadId,
    ) -> Result<Vec<(std::ops::Range<u64>, StackSegment)>, Arc<str>> {
        Ok(Vec::new())
    }

    fn cross(
        &self,
        _stop: &dyn RuntimeStop,
        _thread: ThreadId,
        _frame: &RegisterFile,
        _after_call: bool,
    ) -> Result<Crossing, Arc<str>> {
        Ok(Crossing::Stay)
    }

    fn signals(&self) -> RuntimeSignals {
        RuntimeSignals::default()
    }

    fn hooks(&self) -> &[RuntimeHook] {
        &[]
    }

    fn exception(
        &self,
        _stop: &dyn RuntimeStop,
        _hook: ImageAddress,
        _registers: &RegisterFile,
    ) -> Result<RuntimeException, Arc<str>> {
        Err("CPython reports no exceptions to the debugger".into())
    }

    fn dynamic_value(
        &self,
        _stop: &dyn RuntimeStop,
        _representation: &str,
        _value: StoredValue<'_>,
    ) -> Option<Result<DynamicValue, Arc<str>>> {
        None
    }

    fn stack_mover(&self) -> Option<ImageAddress> {
        None
    }

    fn moving_task(
        &self,
        _stop: &dyn RuntimeStop,
        _registers: &RegisterFile,
    ) -> Result<u64, Arc<str>> {
        Err("CPython moves no task".into())
    }

    fn task_stack(
        &self,
        _stop: &dyn RuntimeStop,
        _task: TaskRef,
    ) -> Result<Option<std::ops::Range<u64>>, Arc<str>> {
        Ok(None)
    }

    fn call_out(
        &self,
        _entry: ImageAddress,
        _registers: &RegisterFile,
    ) -> Option<Result<VirtualAddress, Arc<str>>> {
        None
    }

    fn task_starters(&self) -> Vec<TaskStarter> {
        Vec::new()
    }

    fn started_task(
        &self,
        _stop: &dyn RuntimeStop,
        _starter: ImageAddress,
        _registers: &RegisterFile,
    ) -> Result<Option<StartedTask>, Arc<str>> {
        Ok(None)
    }

    fn task_noun(&self) -> &'static str {
        "task"
    }

    fn driver_role(&self) -> Option<CodeRole> {
        Some(CodeRole::Interpreter)
    }

    fn driven(&self, frame: &StackFrame, inner: Option<&StackFrame>) -> Option<Driven> {
        fn name(frame: &StackFrame) -> Option<&str> {
            let name = match (&frame.function, &frame.symbol) {
                (Some(function), _) => &function.name,
                (None, Some(symbol)) => &symbol.name,
                (None, None) => return None,
            };
            Some(split_from(name))
        }

        self.activation(name(frame)?, inner.and_then(name))
            .then_some(Driven::Interpreted)
    }

    fn activation(&self, name: &str, inner: Option<&str>) -> bool {
        let instruction = |name: &str| split_from(name).starts_with(TAIL_CALL_PREFIX);

        let called = inner.is_some_and(instruction);
        instruction(name) || (split_from(name) == EVALUATION_LOOP && !called)
    }

    fn interpreted(&self, stop: &dyn RuntimeStop) -> Option<Partial<InterpretedStacks>> {
        Some(match &self.reading {
            Ok(reading) => reading.stacks(stop, self.version),
            Err(reason) => Partial {
                value: InterpretedStacks::default(),
                gaps: vec![Arc::clone(reason)],
            },
        })
    }

    fn walked_threads(&self, stop: &dyn RuntimeStop) -> Option<Partial<Vec<WalkedThread>>> {
        Some(match &self.reading {
            Ok(reading) => reading.walked_threads(stop, self.version),
            Err(reason) => Partial {
                value: Vec::new(),
                gaps: vec![Arc::clone(reason)],
            },
        })
    }

    fn sampled_frames(
        &self,
        stop: &dyn RuntimeStop,
        frames: &[SampledFrame],
    ) -> (Vec<InterpretedFrame>, Option<Arc<str>>) {
        match &self.reading {
            Ok(reading) => reading.sampled_frames(stop, frames),
            Err(reason) => (Vec::new(), Some(Arc::clone(reason))),
        }
    }

    fn thread_labels(&self, stop: &dyn RuntimeStop) -> Partial<Vec<ThreadLabels>> {
        match &self.reading {
            Ok(reading) => reading.thread_labels(stop, self.version),
            Err(reason) => Partial {
                value: Vec::new(),
                gaps: vec![Arc::clone(reason)],
            },
        }
    }

    fn interpreted_locals(
        &self,
        stop: &dyn RuntimeStop,
        frame: InterpretedFrameRef,
        budget: &mut InspectionBudget,
    ) -> Result<Vec<InterpretedLocal>, Arc<str>> {
        let reading = self.reading()?;
        let code_type = stop
            .load_bias()
            .load(reading.code_type)
            .ok_or_else(|| Arc::from("CPython's code type lies outside the process"))?;

        reading.values(stop, budget, |values, table| {
            let record = values.reader.record(frame.address, Field::FrameSize)?;
            let (_, code) = frames::Walk {
                reader: values.reader,
                code: table,
                code_type,
            }
            .code_of(&record)?;
            values.locals(table, code, &record)
        })
    }

    fn interpreted_children(
        &self,
        stop: &dyn RuntimeStop,
        (object, part): (InterpretedHandle, &[u64]),
        range: std::ops::Range<u64>,
        budget: &mut InspectionBudget,
    ) -> Result<Vec<InterpretedChild>, Arc<str>> {
        self.reading()?.values(stop, budget, |values, _| {
            values.children(address(object), part, range)
        })
    }

    fn interpreted_name(
        &self,
        stop: &dyn RuntimeStop,
        frame: InterpretedFrameRef,
        name: &str,
        budget: &mut InspectionBudget,
    ) -> Result<Option<InterpretedName>, InterpretedFailure> {
        self.expressions()?.interpreted_frame(
            stop,
            frame.address,
            budget,
            |values, table, (_, code), record| values.name(table, code, record, name),
        )
    }

    fn interpreted_variable(
        &self,
        stop: &dyn RuntimeStop,
        frame: InterpretedFrameRef,
        slot: u32,
        budget: &mut InspectionBudget,
    ) -> Result<InterpretedHandle, InterpretedFailure> {
        self.expressions()?
            .interpreted_frame(
                stop,
                frame.address,
                budget,
                |values, table, (_, code), record| values.variable(table, code, record, slot),
            )
            .map(handle)
    }

    fn interpreted_watch(
        &self,
        stop: &dyn RuntimeStop,
        frame: InterpretedFrameRef,
        slot: u32,
        budget: &mut InspectionBudget,
    ) -> Result<InterpretedWatch, InterpretedFailure> {
        self.expressions()?.interpreted_frame(
            stop,
            frame.address,
            budget,
            |values, table, (address, code), record| {
                Ok(InterpretedWatch {
                    address: values.watched(table, code, record, slot)?,
                    byte_size: 8,
                    code: address,
                })
            },
        )
    }

    fn interpreted_frame_runs(
        &self,
        stop: &dyn RuntimeStop,
        thread: ThreadId,
        frame: VirtualAddress,
        code: VirtualAddress,
        _watched: VirtualAddress,
    ) -> Result<bool, Arc<str>> {
        let reading = self.reading()?;
        let code_type = stop
            .load_bias()
            .load(reading.code_type)
            .ok_or_else(|| Arc::<str>::from("CPython's code type lies outside the process"))?;

        reading.read_values(stop, None, |values, table| {
            let (states, gaps) = threads::thread_states(&values.reader, values.runtime)?;
            let identities = threads::ThreadIds::new(stop)?;
            let mut walk = frames::Walk {
                reader: values.reader,
                code: table,
                code_type,
            };

            for state in states
                .iter()
                .filter(|state| identities.resolve(state.native) == Ok(thread))
            {
                let (frames, end) = walk.thread(state);
                if frames.iter().any(|running| running.frame == frame) {
                    let record = values.reader.record(frame, Field::FrameSize)?;
                    let (running, _) = walk.code_of(&record)?;
                    return Ok(running == code);
                }
                if let Some(end) = end {
                    return Err(end);
                }
            }
            gaps.first().map_or(Ok(false), |gap| Err(Arc::clone(gap)))
        })
    }

    fn sole_thread(&self, stop: &dyn RuntimeStop, thread: ThreadId) -> Result<bool, Arc<str>> {
        let reading = self.reading()?;
        reading.read_values(stop, None, |values, _| {
            let (states, gaps) = threads::thread_states(&values.reader, values.runtime)?;
            if let Some(gap) = gaps.first() {
                return Err(format!("the interpreter's threads cannot all be read: {gap}").into());
            }
            let identities = threads::ThreadIds::new(stop)?;
            Ok(match states.as_slice() {
                [state] => identities.resolve(state.native) == Ok(thread),
                _ => false,
            })
        })
    }

    fn interpreted_watched(&self, bits: u64) -> Result<Option<InterpretedHandle>, Arc<str>> {
        values::reference(&self.reading()?.layout, bits).map(|object| object.map(handle))
    }

    fn interpreted_step(
        &self,
        stop: &dyn RuntimeStop,
        object: InterpretedHandle,
        taken: InterpretedStep<'_>,
        budget: &mut InspectionBudget,
    ) -> Result<InterpretedHandle, InterpretedFailure> {
        self.expressions()?
            .interpreted(stop, budget, |values, _| {
                values.step(address(object), taken)
            })
            .map(handle)
    }

    fn interpreted_operand(
        &self,
        stop: &dyn RuntimeStop,
        object: InterpretedHandle,
        budget: &mut InspectionBudget,
    ) -> Result<InterpretedOperand, InterpretedFailure> {
        self.expressions()?
            .interpreted(stop, budget, |values, _| values.operand(address(object)))
    }

    fn interpreted_length(
        &self,
        stop: &dyn RuntimeStop,
        object: InterpretedHandle,
        budget: &mut InspectionBudget,
    ) -> Result<u64, InterpretedFailure> {
        self.expressions()?
            .interpreted(stop, budget, |values, _| values.length(address(object)))
    }

    fn interpreted_lineage(
        &self,
        stop: &dyn RuntimeStop,
        class: InterpretedHandle,
        budget: &mut InspectionBudget,
    ) -> Result<Vec<microscope_core::TypeIdentity>, InterpretedFailure> {
        self.expressions()?.interpreted(stop, budget, |values, _| {
            values
                .lineage(address(class))
                .map_err(|problem| values.unavailable(problem))
        })
    }

    fn object_types(&self) -> Option<crate::runtime_model::ObjectTypes> {
        Some(crate::runtime_model::ObjectTypes {
            native: "PyObject",
            cast: "py",
        })
    }

    fn interpreted_address(&self, handle: InterpretedHandle) -> Option<VirtualAddress> {
        Some(address(handle))
    }

    fn interpreted_handle(
        &self,
        _stop: &dyn RuntimeStop,
        address: VirtualAddress,
        _budget: &mut InspectionBudget,
    ) -> Result<InterpretedHandle, InterpretedFailure> {
        Ok(handle(address))
    }

    fn interpreted_value(
        &self,
        stop: &dyn RuntimeStop,
        object: InterpretedHandle,
        budget: &mut InspectionBudget,
    ) -> InterpretedSlot {
        match self.reading() {
            Ok(reading) => reading
                .values(stop, budget, |values, _| Ok(values.value(address(object))))
                .unwrap_or_else(InterpretedSlot::Unreadable),
            Err(reason) => InterpretedSlot::Unreadable(reason),
        }
    }
}

#[cfg(test)]
mod tests;
