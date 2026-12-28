use crate::arch::Registers;
use crate::inspect::{ProcessView, TargetView};
use std::cell::{Cell, OnceCell};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::ThreadId as Pid;

use crate::protocol::StopId;
use crate::runtime_model::{
    self, CodeAddress, RuntimeModel, RuntimeStop, RuntimeTask, TaskContext, TaskRef,
};

use crate::unwind::DEFAULT_MAX_FRAMES;
use crate::{
    AddressRange, ColumnNumber, Error, ExecutionContext, ImageAddress, InspectionUsage, LineNumber,
    LoadedModule, ModuleImage, RecordedPlace, Result, RuntimeId, SourceLocation, StackSegment,
    TaskCursor, TaskId, TaskLocation, TaskPage, TaskSnapshot, TaskState, ThreadActivity, ThreadId,
    ThreadLabel, UnwindTermination, VirtualAddress,
};

use super::activation::TaskStack;
use super::frames::{RootOrigin, StackRoot};
use super::holdings;
use super::memory::read_logical_block;
use crate::control::{BreakpointSite, debug_pid, debug_thread_id};
use crate::target::signals::Signal;
use crate::target::tls::TlsModule;
use crate::target::traits::TargetRead;

pub struct TaskSets {
    sets: Arc<[u64]>,
    gaps: Arc<[Arc<str>]>,
}

pub const MAX_TASK_PAGE: usize = 4096;

#[derive(Clone)]
pub struct BoundRuntime {
    pub id: RuntimeId,
    pub module: LoadedModule,
    pub model: Arc<dyn RuntimeModel>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessCode {
    pub process: AddressRange<VirtualAddress>,

    pub image: Option<(crate::ModuleImageId, AddressRange<ImageAddress>)>,
}

impl ProcessCode {
    pub fn holds(
        &self,
        address: VirtualAddress,
        code: Option<(crate::ModuleImageId, ImageAddress)>,
    ) -> bool {
        self.process.contains(address)
            || self
                .image
                .zip(code)
                .is_some_and(|((image, range), (held, address))| {
                    image == held && range.contains(address)
                })
    }
}

pub type RuntimeCache = std::cell::RefCell<
    std::collections::BTreeMap<
        crate::ModuleImageId,
        Vec<std::result::Result<Arc<dyn RuntimeModel>, runtime_model::Unbound>>,
    >,
>;

const RUNTIMES_PER_MODULE: u32 = 4;

fn runtime_id(module: crate::ModuleId, index: usize) -> Option<RuntimeId> {
    let index = u32::try_from(index)
        .ok()
        .filter(|index| *index < RUNTIMES_PER_MODULE)?;

    module
        .get()
        .checked_mul(RUNTIMES_PER_MODULE)?
        .checked_add(index)
        .map(RuntimeId::new)
}

type IdentityPairs = Arc<[(ThreadId, crate::runtime_model::TargetThreadId)]>;

static EMPTY_REPORTED_LOCALS: BTreeMap<VirtualAddress, crate::runtime_model::ReportedLocals> =
    BTreeMap::new();

struct ProcessStop<'a, P> {
    ptrace: &'a P,
    process: crate::ProcessId,
    main_thread: Pid,

    reader: Pid,
    breakpoints: &'a std::collections::BTreeMap<VirtualAddress, BreakpointSite>,
    bias: crate::LoadBias,

    tls: Option<TlsModule>,

    usage: Option<&'a Cell<InspectionUsage>>,

    threads: Vec<ThreadId>,

    task_sets: Vec<u64>,

    memory: Option<&'a crate::runtime_model::StopMemory>,
    identities: OnceCell<IdentityPairs>,

    locals: &'a std::collections::BTreeMap<VirtualAddress, crate::runtime_model::ReportedLocals>,
}

fn unique_target(
    ids: &[(ThreadId, crate::runtime_model::TargetThreadId)],
    thread: ThreadId,
) -> Option<crate::runtime_model::TargetThreadId> {
    let first = ids.partition_point(|(host, _)| *host < thread);
    let rest = ids.get(first..)?;
    let &(host, target) = rest.first()?;

    (host == thread && rest.get(1).is_none_or(|(host, _)| *host != thread)).then_some(target)
}

impl<P: TargetRead> ProcessStop<'_, P> {
    fn thread_identities(&self) -> Arc<[(ThreadId, crate::runtime_model::TargetThreadId)]> {
        Arc::clone(self.identities.get_or_init(|| {
            let read = || {
                let threads = self
                    .threads
                    .iter()
                    .filter_map(|&thread| debug_pid(thread).ok())
                    .collect::<Vec<_>>();
                self.ptrace
                    .target_thread_ids(self.process, &threads)
                    .into_iter()
                    .map(|(thread, target)| (debug_thread_id(thread), target))
                    .collect::<Vec<_>>()
            };
            self.memory.map_or_else(
                || {
                    let mut ids = read();
                    ids.sort_unstable();
                    ids.dedup();
                    ids.into()
                },
                |memory| memory.thread_identities(&self.threads, read),
            )
        }))
    }
}

fn blocked_futex(target: crate::TargetDescription, registers: &Registers) -> Option<u64> {
    // EINTR, ERESTARTSYS, ERESTARTNOINTR, ERESTARTNOHAND, ERESTART_RESTARTBLOCK.
    const INTERRUPTED: [i64; 5] = [-4, -512, -513, -514, -516];

    if target.os != crate::TargetOs::Linux {
        return None;
    }
    let expected = match target.architecture {
        crate::Architecture::X86_64 => crate::target::events::LINUX_X86_64_SYS_FUTEX,
        crate::Architecture::Aarch64 => crate::target::events::LINUX_AARCH64_SYS_FUTEX,
    };
    let [address, ..] = registers.syscall_arguments(registers.syscall_audit_arch());
    (registers.syscall_number(crate::TargetOs::Linux) == expected
        && INTERRUPTED.contains(&registers.syscall_result().cast_signed()))
    .then_some(address)
}

impl<P: TargetRead> RuntimeStop for ProcessStop<'_, P> {
    fn target(&self) -> crate::TargetDescription {
        self.ptrace.target()
    }

    fn target_thread_id(&self, thread: ThreadId) -> Option<crate::runtime_model::TargetThreadId> {
        if self.threads.binary_search(&thread).is_err() {
            return None;
        }
        let ids = self.thread_identities();
        unique_target(&ids, thread)
    }

    fn target_thread_ids(
        &self,
        threads: &[ThreadId],
    ) -> Vec<(ThreadId, crate::runtime_model::TargetThreadId)> {
        let ids = self.thread_identities();
        threads
            .iter()
            .filter(|thread| self.threads.binary_search(thread).is_ok())
            .filter_map(|&thread| Some((thread, unique_target(&ids, thread)?)))
            .collect()
    }

    fn read(&self, address: VirtualAddress, bytes: &mut [u8]) -> bool {
        if let Some(usage) = self.usage {
            let mut counted = usage.get();
            counted.memory_reads += 1;
            counted.memory_bytes += bytes.len() as u64;
            usage.set(counted);
        }

        match read_logical_block(
            self.ptrace,
            self.reader,
            self.breakpoints,
            address,
            bytes.len(),
        ) {
            Ok(read) if read.bytes.len() == bytes.len() => {
                bytes.copy_from_slice(&read.bytes);
                true
            }
            _ => false,
        }
    }

    fn memory(&self) -> Option<&crate::runtime_model::StopMemory> {
        self.memory
    }

    fn reported_locals(
        &self,
        frame: VirtualAddress,
    ) -> Option<crate::runtime_model::ReportedLocals> {
        self.locals.get(&frame).cloned()
    }

    fn blocked_futex(&self, thread: ThreadId) -> Option<u64> {
        let pid = debug_pid(thread).ok()?;
        let registers = self.ptrace.registers(pid).ok()?;
        blocked_futex(self.ptrace.target(), &registers)
    }

    fn thread_pointer(&self, thread: ThreadId) -> Option<u64> {
        let pid = debug_pid(thread).ok()?;
        self.ptrace
            .registers(pid)
            .ok()
            .map(|registers| registers.thread_pointer())
    }

    fn module_thread_local(
        &self,
        thread: ThreadId,
        offset: u64,
    ) -> std::result::Result<VirtualAddress, Arc<str>> {
        let module = self
            .tls
            .ok_or("the C library names no block of the module's thread-local storage")?;
        let pid = debug_pid(thread).map_err(|error| Arc::<str>::from(error.to_string()))?;
        self.ptrace.tls_address(pid, module, offset)
    }

    fn instruction(&self, thread: ThreadId) -> Option<VirtualAddress> {
        let pid = debug_pid(thread).ok()?;
        self.ptrace
            .registers(pid)
            .ok()
            .map(|registers| registers.program_counter())
    }

    fn load_bias(&self) -> crate::LoadBias {
        self.bias
    }

    fn task_sets(&self) -> Vec<u64> {
        self.task_sets.clone()
    }

    fn threads(&self) -> Vec<ThreadId> {
        self.threads.clone()
    }

    fn main_thread(&self) -> Option<ThreadId> {
        let main = self.main_thread;
        self.threads.binary_search(&main).is_ok().then_some(main)
    }
}

pub fn runtimes<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
) -> Vec<BoundRuntime> {
    loaded_images(view, process)
        .filter(|(module, _)| module.window.is_none())
        .flat_map(|(module, image)| {
            bind_runtimes(view, image)
                .into_iter()
                .enumerate()
                .filter_map(move |(index, model)| {
                    Some(BoundRuntime {
                        id: runtime_id(module.id, index)?,
                        module,
                        model: model.ok()?,
                    })
                })
        })
        .collect()
}

pub fn unbound_runtimes<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
) -> Vec<Arc<str>> {
    loaded_images(view, process)
        .flat_map(|(_, image)| bind_runtimes(view, image))
        .filter_map(|runtime| Some(runtime.err()?.reason))
        .collect()
}

pub fn loaded_images<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
) -> impl Iterator<Item = (LoadedModule, &'a Arc<ModuleImage>)> {
    std::iter::once((process.loaded_module, &view.main.image)).chain(
        view.modules
            .values()
            .filter(|module| module.loaded.id != process.loaded_module.id)
            .map(|module| (module.loaded, &module.image)),
    )
}

pub fn module_holding<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    address: VirtualAddress,
) -> Option<(&'a Arc<ModuleImage>, ImageAddress)> {
    loaded_images(view, process).find_map(|(module, image)| {
        module
            .image_address(address)
            .ok()
            .filter(|address| image.contains_address(*address))
            .map(|address| (image, address))
    })
}

pub fn bind_runtimes<P: TargetRead>(
    view: &TargetView<'_, P>,
    image: &Arc<ModuleImage>,
) -> Vec<std::result::Result<Arc<dyn RuntimeModel>, runtime_model::Unbound>> {
    view.runtime_models
        .borrow_mut()
        .entry(image.id())
        .or_insert_with(|| crate::runtime_extensions::detect_runtimes(&(Arc::clone(image) as _)))
        .clone()
}

pub fn runtime_process_code<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    runtimes: &[BoundRuntime],
    reader: Pid,
) -> Vec<Vec<ProcessCode>> {
    runtimes
        .iter()
        .map(|runtime| {
            let ranges = with_runtime_stop(view, process, runtime, reader, |stop| {
                runtime
                    .model
                    .jit_code()
                    .map_or_else(Vec::new, |jit| jit.process_code(stop))
            });
            ranges
                .into_iter()
                .map(|range| ProcessCode {
                    process: range,
                    image: image_range(view, process, &runtime.module, range),
                })
                .collect()
        })
        .collect()
}

fn image_range<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    module: &LoadedModule,
    range: AddressRange<VirtualAddress>,
) -> Option<(crate::ModuleImageId, AddressRange<ImageAddress>)> {
    let last = VirtualAddress::new(range.end.get().checked_sub(1)?);
    let held = |address| {
        module_holding(view, process, address)
            .filter(|(image, _)| image.id() == module.image)
            .map(|(_, address)| address)
    };
    let start = held(range.start)?;
    let last = held(last)?;
    let end = ImageAddress::new(last.get().checked_add(1)?);
    (start <= last).then_some((module.image, AddressRange { start, end }))
}

pub fn with_runtime_stop<'a, T, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    runtime: &BoundRuntime,
    reader: Pid,
    read: impl FnOnce(&dyn RuntimeStop) -> T,
) -> T {
    with_counted_runtime_stop(view, process, runtime, reader, None, read)
}

fn with_counted_runtime_stop<'a, T, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    runtime: &BoundRuntime,
    reader: Pid,
    usage: Option<&Cell<InspectionUsage>>,
    read: impl FnOnce(&dyn RuntimeStop) -> T,
) -> T {
    with_process_stop(view, process, &runtime.module, reader, usage, read)
}

pub fn with_module_stop<'a, T, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    module: &LoadedModule,
    reader: Pid,
    read: impl FnOnce(&dyn RuntimeStop) -> T,
) -> T {
    with_process_stop(view, process, module, reader, None, read)
}

pub fn with_process_stop<'a, T, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    module: &LoadedModule,
    reader: Pid,
    usage: Option<&Cell<InspectionUsage>>,
    read: impl FnOnce(&dyn RuntimeStop) -> T,
) -> T {
    read(&ProcessStop {
        ptrace: view.ptrace,
        process: process.tgid,
        main_thread: process.main_thread,
        reader,
        breakpoints: process.breakpoints,
        bias: module.load_bias,
        tls: view.modules.get(&module.id).and_then(|module| module.tls),
        usage,
        threads: process
            .threads
            .pids()
            .into_iter()
            .map(debug_thread_id)
            .collect(),
        task_sets: process
            .stop
            .and_then(|stop| {
                let found = stop.caches.task_sets.borrow();
                found.as_ref().map(|found| found.sets.to_vec())
            })
            .unwrap_or_default(),
        memory: process
            .stop
            .map(|stop| &stop.caches.memory)
            .or_else(|| process.inspectors?.memory.as_ref()),
        identities: OnceCell::new(),
        locals: process
            .inspectors
            .map_or(&EMPTY_REPORTED_LOCALS, |inspectors| &inspectors.locals),
    })
}

pub fn task_sets<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
) -> Arc<[Arc<str>]> {
    let Some(stop) = process.stop else {
        return Arc::from([]);
    };

    if let Some(found) = stop.caches.task_sets.borrow().as_ref() {
        return Arc::clone(&found.gaps);
    }

    let (sets, gaps) = find_task_sets(view, process, stop.triggering_thread);
    let gaps: Arc<[Arc<str>]> = gaps.into();
    *stop.caches.task_sets.borrow_mut() = Some(TaskSets {
        sets: sets.into(),
        gaps: Arc::clone(&gaps),
    });

    gaps
}

fn find_task_sets<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    reader: Pid,
) -> (Vec<u64>, Vec<Arc<str>>) {
    use crate::inspect::frames::{expand_backtrace, physical_stack, root_presentation};
    let runtimes = runtimes(view, process);

    let mut sets = Vec::new();
    let mut gaps = Vec::new();
    if runtimes.is_empty() {
        return (Vec::new(), gaps);
    }

    let modules = view.unwind_modules(process);

    for pid in process.threads.pids() {
        if thread_activity(view, process, pid) != Some(ThreadActivity::Outside) {
            continue;
        }

        let root = StackRoot::of_thread(pid);
        let expanded = root_presentation(view, &root).and_then(|presentation| {
            let stack = physical_stack(view, process, &root, DEFAULT_MAX_FRAMES)?;
            let expanded = expand_backtrace(
                view,
                process,
                &root,
                &stack,
                DEFAULT_MAX_FRAMES,
                &modules,
                presentation.as_ref(),
            )?;
            Ok((stack, expanded))
        });
        let (stack, expanded) = match expanded {
            Ok(expanded) => expanded,
            Err(error) => {
                gaps.push(
                    format!(
                        "thread {}'s stack, where it may drive tasks, cannot be read: {error}",
                        debug_thread_id(pid)
                    )
                    .into(),
                );
                continue;
            }
        };

        if expanded.trace.termination != UnwindTermination::Complete
            && runtimes
                .iter()
                .filter_map(|r| r.model.async_futures())
                .any(runtime_model::AsyncFutureRuntime::has_task_sets)
        {
            gaps.push(
                format!(
                    "thread {}'s stack, where it may drive a local set, ends before its outermost frame: {}",
                    debug_thread_id(pid),
                    expanded.trace.termination
                )
                .into(),
            );
        }

        let unread_set = |gaps: &mut Vec<Arc<str>>, reason: &str| {
            let gap: Arc<str> = format!(
                "thread {} drives a future that may run a local set, whose tasks are not listed: {reason}",
                debug_thread_id(pid),
            )
            .into();
            if !gaps.contains(&gap) {
                gaps.push(gap);
            }
        };
        let (driven, unread) = crate::inspect::async_frames::driven_futures(
            view, process, &root, &stack, &modules, &expanded,
        );
        let may_run = |ty: &crate::TypeReference| {
            runtimes.iter().any(|r| {
                r.module.image == ty.image
                    && r.model
                        .async_futures()
                        .is_some_and(|f| f.may_run_task_set(*ty))
            })
        };
        if driven.is_empty()
            && let Some(lost) = unread
                .iter()
                .find(|unread| unread.declared.as_ref().is_some_and(may_run))
        {
            unread_set(&mut gaps, &lost.reason);
        }

        for (module, future) in &driven {
            collect_held_sets(
                view,
                process,
                reader,
                &runtimes,
                module.loaded.image,
                future,
                &mut sets,
                |reason| unread_set(&mut gaps, reason),
            );
        }
    }

    (sets, gaps)
}

#[expect(
    clippy::too_many_arguments,
    reason = "held-set collection threads target/process views, runtime bindings, and gap sink"
)]
fn collect_held_sets<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    reader: Pid,
    runtimes: &[BoundRuntime],
    image: crate::ModuleImageId,
    future: &runtime_model::DrivenFuture,
    sets: &mut Vec<u64>,
    mut on_gap: impl FnMut(&str),
) {
    for (runtime, futures) in runtimes
        .iter()
        .filter(|r| r.module.image == image)
        .filter_map(|r| Some((r, r.model.async_futures()?)))
    {
        let held = with_runtime_stop(view, process, runtime, reader, |stop| {
            futures.held_task_sets(stop, future)
        });
        for reason in &held.gaps {
            on_gap(reason);
        }
        for set in held.value {
            if !sets.contains(&set) {
                sets.push(set);
            }
        }
    }
}

pub fn task_ref(process: &ProcessView<'_>, task: TaskId) -> TaskRef {
    TaskRef {
        number: task.number,
        locator: process
            .stop
            .and_then(|stop| stop.caches.task_locators.borrow().get(&task).copied()),
    }
}

pub fn tasks<P: TargetRead>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    from: Option<TaskCursor>,
    limit: usize,
    program_only: bool,
) -> Result<TaskPage> {
    let process = view.process.as_ref().ok_or(Error::NotRunning)?;
    process.validate_public_stop(Some(stop_id))?;
    let reader = process.stop.ok_or(Error::NotStopped)?.triggering_thread;
    let limit = limit.clamp(1, MAX_TASK_PAGE);
    let runtimes = runtimes(view, process);
    let mut cursor = from.unwrap_or(TaskCursor {
        runtime: 0,
        position: 0,
    });
    let mut tasks = Vec::new();

    let set_gaps = task_sets(view, process);
    let mut gaps = if from.is_none() {
        let mut gaps = unbound_runtimes(view, process);
        gaps.extend(set_gaps.iter().cloned());
        gaps
    } else {
        Vec::new()
    };
    let mut notes = Vec::new();

    let usage = Cell::new(InspectionUsage::default());

    while let Some(runtime) = runtimes.get(cursor.runtime) {
        let Some(task_rt) = runtime.model.task_runtime() else {
            cursor = TaskCursor {
                runtime: cursor.runtime + 1,
                position: 0,
            };
            continue;
        };
        if let Some(reason) = task_rt.tasks_unsupported() {
            if from.is_none() {
                notes.push(Arc::from(reason));
            }
            cursor = TaskCursor {
                runtime: cursor.runtime + 1,
                position: 0,
            };
            continue;
        }
        let page =
            with_counted_runtime_stop(view, process, runtime, reader, Some(&usage), |stop| {
                task_rt.tasks(stop, cursor.position, limit - tasks.len(), program_only)
            });
        gaps.extend(page.gaps);
        if let Some(stop) = process.stop {
            stop.caches
                .task_locators
                .borrow_mut()
                .extend(page.value.tasks.iter().map(|task| {
                    (
                        TaskId {
                            runtime: runtime.id,
                            number: task.number,
                        },
                        task.locator,
                    )
                }));
        }

        tasks.extend(
            page.value
                .tasks
                .iter()
                .map(|task| task_snapshot(view, process, runtime, task)),
        );
        cursor = page.value.next.map_or(
            TaskCursor {
                runtime: cursor.runtime + 1,
                position: 0,
            },
            |position| TaskCursor {
                runtime: cursor.runtime,
                position,
            },
        );
        if tasks.len() == limit {
            break;
        }
    }

    let phase = crate::span!("tasks awaiting");
    for task in &mut tasks {
        if task.state == TaskState::Blocked
            && let Some(awaiting) = crate::inspect::async_frames::task_awaiting(
                view, process, stop_id, task.id, reader, &usage,
            )
        {
            task.detail = Some(awaiting);
        }
    }
    drop(phase);

    Ok(TaskPage {
        tasks: tasks.into(),
        next: (cursor.runtime < runtimes.len()).then_some(cursor),
        gaps: gaps.into(),
        notes: notes.into(),
        usage: usage.get(),
    })
}

fn task_snapshot<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    runtime: &BoundRuntime,
    task: &RuntimeTask,
) -> TaskSnapshot {
    let id = |number| TaskId {
        runtime: runtime.id,
        number,
    };

    let code = |code: CodeAddress| task_location(view, process, code);
    TaskSnapshot {
        id: id(task.number),
        noun: runtime
            .model
            .task_runtime()
            .map_or("task", runtime_model::TaskRuntime::task_noun),
        state: task.state.clone(),
        detail: task.detail.clone(),
        thread: task.thread,
        resume: task.resume.map(code).or_else(|| {
            let callback = task.callback.as_ref()?;
            let mut location = callback.place.as_ref().map_or_else(
                || TaskLocation {
                    address: None,
                    module: Some(runtime.module.id),
                    function: None,
                    source: None,
                    recorded: None,
                },
                |place| recorded_location(view, process, &runtime.module, place),
            );
            location.function = Some(Arc::clone(&callback.function));
            Some(location)
        }),
        creation: task.creation.map(code).or_else(|| {
            task.spawned
                .as_ref()
                .map(|place| recorded_location(view, process, &runtime.module, place))
        }),
        entry: task.entry.map(|address| {
            code(CodeAddress {
                address,
                after_call: false,
            })
        }),
        parent: task.parent.map(id),
        internal: task.internal,
        labels: task.labels.clone().into(),
        object: (task.locator != 0).then(|| VirtualAddress::new(task.locator)),
        stackless: task.stackless,
    }
}

fn task_location<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    code: CodeAddress,
) -> TaskLocation {
    let lookup = if code.after_call {
        VirtualAddress::new(code.address.get().saturating_sub(1))
    } else {
        code.address
    };

    let found = std::iter::once((process.loaded_module, &view.main.image))
        .chain(
            view.modules
                .values()
                .map(|module| (module.loaded, &module.image)),
        )
        .find_map(|(module, image)| {
            let address: ImageAddress = module.image_address(lookup).ok()?;
            image
                .contains_address(address)
                .then(|| (module, image.locate(address)))
        });
    let Some((module, location)) = found else {
        return TaskLocation {
            address: Some(code.address),
            module: None,
            function: None,
            source: None,
            recorded: None,
        };
    };

    TaskLocation {
        address: Some(code.address),
        module: Some(module.id),
        function: location
            .function
            .map(|function| function.name)
            .or_else(|| location.symbol.map(|symbol| symbol.name)),
        source: location.source,
        recorded: None,
    }
}

fn recorded_location<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    module: &LoadedModule,
    place: &RecordedPlace,
) -> TaskLocation {
    let image = if module.id == process.loaded_module.id {
        Some(&view.main.image)
    } else {
        view.modules.get(&module.id).map(|found| &found.image)
    };

    let source = image
        .and_then(|image| {
            image
                .source_file_matching(std::path::Path::new(&*place.path))
                .ok()
        })
        .and_then(|file| {
            Some(SourceLocation {
                file: file.id,
                line: LineNumber::new(u64::from(place.line))?,
                column: ColumnNumber::new(u64::from(place.column)),
            })
        });

    TaskLocation {
        address: None,
        module: Some(module.id),
        function: None,
        source,
        recorded: Some(place.clone()),
    }
}

pub fn thread_activity<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    pid: Pid,
) -> Option<ThreadActivity> {
    let Some(stop) = process.stop else {
        return read_thread_activity(view, process, pid);
    };

    if let Some(known) = stop.caches.activities.borrow().get(&pid) {
        return known.clone();
    }

    let activity = read_thread_activity(view, process, pid);
    stop.caches
        .activities
        .borrow_mut()
        .insert(pid, activity.clone());
    activity
}

pub fn current_task<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    pid: Pid,
) -> Option<std::result::Result<Option<TaskId>, Arc<str>>> {
    let runtimes = runtimes(view, process);
    let mut found = crate::inspect::runtimes::unbound_runtimes(view, process)
        .into_iter()
        .next()
        .map_or_else(
            || (!runtimes.is_empty()).then_some(Ok(None)),
            |reason| Some(Err(reason)),
        );

    for runtime in &runtimes {
        let Some(task_rt) = runtime.model.task_runtime() else {
            continue;
        };
        let current = with_runtime_stop(view, process, runtime, pid, |stop| {
            task_rt.current_task(stop, debug_thread_id(pid))
        });
        match current {
            Ok(Some(number)) => {
                return Some(Ok(Some(TaskId {
                    runtime: runtime.id,
                    number,
                })));
            }
            Ok(None) => {}
            Err(reason) => found = Some(Err(reason)),
        }
    }

    found
}

pub fn thread_labels<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    pid: Pid,
) -> Arc<[ThreadLabel]> {
    let Some(stop) = process.stop else {
        return Arc::from([]);
    };
    if stop.caches.labels.borrow().is_none() {
        let labels = read_thread_labels(view, process);
        *stop.caches.labels.borrow_mut() = Some(labels);
    }
    stop.caches
        .labels
        .borrow()
        .as_ref()
        .and_then(|labels| labels.get(&pid).cloned())
        .unwrap_or_else(|| Arc::from([]))
}

fn read_thread_labels<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
) -> BTreeMap<Pid, Arc<[ThreadLabel]>> {
    let live: BTreeSet<Pid> = process.threads.live_pids();
    let stopped: Vec<Pid> = process.threads.stopped_pids();

    let copies = view.copy_modules();
    let runtimes = runtimes(view, process);
    let mut seen = Vec::new();
    let mut labels: BTreeMap<Pid, Vec<ThreadLabel>> = BTreeMap::new();
    for runtime in runtimes
        .iter()
        .filter(|runtime| !copies.contains(&runtime.module.id))
    {
        let Some(jit) = runtime.model.jit_code() else {
            continue;
        };
        for &pid in &stopped {
            let holding = with_runtime_stop(view, process, runtime, pid, |stop| {
                jit.thread_holding(stop, debug_thread_id(pid))
            });
            let holding = match holding {
                None => None,
                Some(runtime_model::ThreadHolding {
                    kind,
                    identity: Ok(identity),
                }) => Some((kind, identity)),
                Some(runtime_model::ThreadHolding {
                    kind,
                    identity: Err(reason),
                }) => {
                    labels.entry(pid).or_default().push(ThreadLabel {
                        runtime: runtime.id,
                        kind: kind.into(),
                        value: Err(reason),
                    });
                    continue;
                }
            };
            seen.push(holdings::Sighting {
                thread: pid,
                runtime: runtime.id,
                holding,
            });
        }
    }

    let numbers = process.holdings.borrow_mut().number(&live, &seen);
    for (sighting, number) in seen.iter().zip(numbers) {
        let Some((kind, _)) = sighting.holding else {
            continue;
        };
        labels
            .entry(sighting.thread)
            .or_default()
            .push(ThreadLabel {
                runtime: sighting.runtime,
                kind: kind.into(),
                value: number
                    .map(|number| number.to_string().into())
                    .ok_or_else(|| "the debugger has no number left to give it".into()),
            });
    }
    labels
        .into_iter()
        .map(|(pid, mut labels)| {
            labels.sort_by(|a, b| (a.runtime, &a.kind).cmp(&(b.runtime, &b.kind)));
            (pid, labels.into())
        })
        .collect()
}

fn read_thread_activity<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    pid: Pid,
) -> Option<ThreadActivity> {
    let runtimes = runtimes(view, process);

    let mut found = crate::inspect::runtimes::unbound_runtimes(view, process)
        .into_iter()
        .next()
        .map_or_else(
            || (!runtimes.is_empty()).then_some(ThreadActivity::Outside),
            |reason| Some(ThreadActivity::Unknown(reason)),
        );

    for runtime in &runtimes {
        let Some(task_rt) = runtime.model.task_runtime() else {
            continue;
        };
        let activity = with_runtime_stop(view, process, runtime, pid, |stop| {
            task_rt.thread_activity(stop, debug_thread_id(pid))
        });
        match activity {
            runtime_model::ThreadActivity::Task { number, stack } => {
                return Some(ThreadActivity::Task {
                    task: TaskId {
                        runtime: runtime.id,
                        number,
                    },
                    stack,
                });
            }
            runtime_model::ThreadActivity::Idle => {
                if found == Some(ThreadActivity::Outside) {
                    found = Some(ThreadActivity::Idle);
                }
            }
            runtime_model::ThreadActivity::Outside => {}
            runtime_model::ThreadActivity::Unknown(reason) => {
                found = Some(ThreadActivity::Unknown(reason));
            }
        }
    }

    found
}

pub fn task_stack<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    pid: Pid,
) -> Option<TaskStack> {
    let Some(ThreadActivity::Task { task, .. }) = thread_activity(view, process, pid) else {
        return None;
    };

    let runtime = crate::inspect::runtimes::runtimes(view, process)
        .into_iter()
        .find(|runtime| runtime.id == task.runtime)?;
    let switching = runtime.model.stack_switching()?;
    let stacks = with_runtime_stop(view, process, &runtime, pid, |stop| {
        switching.thread_stacks(stop, debug_thread_id(pid))
    });

    stacks
        .ok()?
        .into_iter()
        .find(|(_, segment)| *segment == StackSegment::Task)
        .map(|(bounds, _)| TaskStack {
            task,
            low: bounds.start,
            high: bounds.end,
        })
}

pub fn task_stack_bounds<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    task: TaskId,
) -> std::result::Result<Option<std::ops::Range<u64>>, Arc<str>> {
    let runtime = crate::inspect::runtimes::runtimes(view, process)
        .into_iter()
        .find(|runtime| runtime.id == task.runtime)
        .ok_or("the task's runtime is no longer loaded")?;
    with_runtime_stop(view, process, &runtime, process.memory_thread(), |stop| {
        runtime
            .model
            .stack_switching()
            .map_or(Ok(None), |switching| {
                switching.task_stack(stop, task_ref(process, task))
            })
    })
}

pub fn defers<P: TargetRead>(view: &TargetView<'_, P>, signal: Signal) -> bool {
    view.process.as_ref().is_some_and(|process| {
        loaded_images(view, process)
            .flat_map(|(_, image)| bind_runtimes(view, image))
            .any(|runtime| {
                let deferrable = match &runtime {
                    Ok(model) => model.signals().deferrable,
                    Err(unbound) => unbound.deferrable,
                };

                deferrable.contains(&signal.number())
            })
    })
}

pub fn stack_root<P: TargetRead>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    context: ExecutionContext,
) -> Result<StackRoot> {
    let task = match context {
        ExecutionContext::Thread(thread) => {
            return Ok(StackRoot::of_thread(debug_pid(thread)?));
        }
        ExecutionContext::Task(task) => task,
    };

    let process = view.process.as_ref().ok_or(Error::NotRunning)?;
    process.validate_public_stop(Some(stop_id))?;
    let reader = process.stop.ok_or(Error::NotStopped)?.triggering_thread;

    task_root(view, process, task, reader)?.ok_or(Error::UnknownTask(task))
}

pub fn task_root<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    task: TaskId,
    reader: Pid,
) -> Result<Option<StackRoot>> {
    let Some(runtime) = crate::inspect::runtimes::runtimes(view, process)
        .into_iter()
        .find(|runtime| runtime.id == task.runtime)
    else {
        return Ok(None);
    };

    task_sets(view, process);
    let found = with_runtime_stop(view, process, &runtime, reader, |stop| {
        runtime.model.task_runtime().map_or(Ok(None), |tasks| {
            tasks.task_context(stop, task_ref(process, task))
        })
    });
    let origin = match found {
        Ok(Some(TaskContext::OnThread(thread))) => RootOrigin::Thread(debug_pid(thread)?),
        Ok(Some(TaskContext::Saved {
            registers,
            after_call,
        })) => RootOrigin::Saved {
            registers,
            after_call,
            reader,
        },
        Ok(Some(TaskContext::Suspended { future, ty })) => RootOrigin::Suspended {
            future,
            ty,
            module: runtime.module,
            reader,
        },
        Ok(Some(TaskContext::Interpreted { frames, end })) => RootOrigin::Interpreted {
            runtime: runtime.id,
            frames,
            end,
            reader,
        },
        Ok(None) => return Ok(None),
        Ok(Some(TaskContext::Ended(reason))) | Err(reason) => {
            return Err(Error::TaskUnavailable { task, reason });
        }
    };

    Ok(Some(StackRoot {
        context: ExecutionContext::Task(task),
        origin,
    }))
}

pub fn context_thread<P: TargetRead>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    context: ExecutionContext,
) -> Result<Pid> {
    let root = stack_root(view, stop_id, context)?;
    match (root.thread(), context) {
        (Some(pid), _) => Ok(pid),
        (None, ExecutionContext::Task(task)) => Err(Error::TaskParked(task)),
        (None, ExecutionContext::Thread(thread)) => Err(Error::UnknownThread(thread)),
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    use crate::runtime_model::TargetThreadId;

    struct Edge {
        reads: Cell<usize>,
        pairs: Vec<(Pid, TargetThreadId)>,
    }

    impl TargetRead for Edge {
        fn target_thread_ids(&self, _: crate::ProcessId, _: &[Pid]) -> Vec<(Pid, TargetThreadId)> {
            self.reads.set(self.reads.get() + 1);
            self.pairs.clone()
        }
        fn read_word(&self, _: Pid, _: u64) -> Result<u64> {
            Err(Error::internal("identity queries read no memory"))
        }
        fn registers(&self, _: Pid) -> Result<Registers> {
            Err(Error::internal("identity queries read no registers"))
        }
    }

    fn stop<'a>(
        edge: &'a Edge,
        sites: &'a std::collections::BTreeMap<VirtualAddress, BreakpointSite>,
        memory: Option<&'a crate::runtime_model::StopMemory>,
    ) -> ProcessStop<'a, Edge> {
        ProcessStop {
            ptrace: edge,
            process: crate::ProcessId::new(5000),
            main_thread: Pid::new(5000),
            reader: Pid::new(5000),
            breakpoints: sites,
            bias: crate::LoadBias::default(),
            tls: None,
            usage: None,
            threads: vec![ThreadId::new(7), ThreadId::new(5000)],
            task_sets: Vec::new(),
            memory,
            identities: OnceCell::new(),
            locals: &NO_LOCALS,
        }
    }

    static NO_LOCALS: std::collections::BTreeMap<
        VirtualAddress,
        crate::runtime_model::ReportedLocals,
    > = std::collections::BTreeMap::new();

    #[test]
    fn identity_queries_share_one_batch_with_and_without_a_published_stop() {
        let host = ThreadId::new(5000);
        let target = TargetThreadId::new(7).unwrap();
        let edge = Edge {
            reads: Cell::new(0),
            pairs: vec![
                (Pid::new(5000), target),
                (Pid::new(7), TargetThreadId::new(8).unwrap()),
            ],
        };
        let sites = std::collections::BTreeMap::new();
        let current = stop(&edge, &sites, None);
        assert_eq!(current.target_thread_id(host), Some(target));
        assert_eq!(current.target_thread_ids(&[host]), [(host, target)]);
        assert_eq!(edge.reads.get(), 1);
        let memory = crate::runtime_model::StopMemory::default();
        assert_eq!(
            stop(&edge, &sites, Some(&memory)).target_thread_id(host),
            Some(target)
        );
        assert_eq!(
            stop(&edge, &sites, Some(&memory)).target_thread_id(host),
            Some(target)
        );
        assert_eq!(edge.reads.get(), 2);
        let memory = crate::runtime_model::StopMemory::default();
        assert_eq!(
            stop(&edge, &sites, Some(&memory)).target_thread_id(host),
            Some(target)
        );
        assert_eq!(edge.reads.get(), 3);
    }

    #[test]
    fn identity_cache_retries_when_a_provider_substitutes_an_unrequested_host() {
        let host = ThreadId::new(5000);
        let target = crate::runtime_model::TargetThreadId::new(7).unwrap();
        let other = crate::runtime_model::TargetThreadId::new(8).unwrap();
        let mut edge = Edge {
            reads: Cell::new(0),
            pairs: vec![(Pid::new(5000), target), (Pid::new(9), other)],
        };
        let sites = std::collections::BTreeMap::new();
        let memory = crate::runtime_model::StopMemory::default();
        assert_eq!(
            stop(&edge, &sites, Some(&memory)).target_thread_id(host),
            Some(target)
        );
        edge.pairs = vec![(Pid::new(5000), target), (Pid::new(7), other)];
        assert_eq!(
            stop(&edge, &sites, Some(&memory)).target_thread_id(ThreadId::new(7)),
            Some(other)
        );
        assert_eq!(edge.reads.get(), 2);
    }

    #[test]
    fn conflicting_host_pairs_are_rejected_by_single_and_batch_queries() {
        let host = ThreadId::new(5000);
        let edge = Edge {
            reads: Cell::new(0),
            pairs: vec![
                (Pid::new(5000), TargetThreadId::new(7).unwrap()),
                (Pid::new(5000), TargetThreadId::new(8).unwrap()),
            ],
        };
        let sites = std::collections::BTreeMap::new();
        let current = stop(&edge, &sites, None);
        assert_eq!(current.target_thread_id(host), None);
        assert!(current.target_thread_ids(&[host]).is_empty());
        assert_eq!(edge.reads.get(), 1);
        let memory = crate::runtime_model::StopMemory::default();
        assert_eq!(
            stop(&edge, &sites, Some(&memory)).target_thread_id(host),
            None
        );
        assert!(
            stop(&edge, &sites, Some(&memory))
                .target_thread_ids(&[host])
                .is_empty()
        );
        assert_eq!(
            edge.reads.get(),
            3,
            "conflicting evidence is never retained across queries"
        );
    }
}
