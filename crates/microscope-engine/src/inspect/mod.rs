//! Platform-neutral read-only inspection over a stopped process or core dump.
//!
//! All inspection entry points operate on a transient [`TargetView`] built by
//! borrowing disjoint session and stop state (from either a live `Controller`
//! or a `PostMortemDriver`) without owning `ptrace`, breakpoints, or channel state.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::control::code_copies::Copy as CodeCopy;
use crate::control::inspector::Inspectors;
use crate::control::{
    BreakpointOwner, BreakpointSite, MainProgram, RuntimeModule, TargetError, backend_error,
};
use crate::protocol::{Breakpoint, FramePresentation, StopId, StopReason};
use crate::target::signals::SignalPolicies;
use crate::target::traits::TargetRead;
use crate::unwind::{UnwindModule, unwind_module_for};
use crate::{
    AddressDescription, BreakpointLocation, CodeInstanceId, Error, ExecutionContext, LoadedModule,
    LoadedModuleRecord, LoadedModuleSnapshot, ModuleAddress, ModuleId, ProcessId, Result,
    StackFrameId, StoppedSelection, ThreadId as Pid, TrapAddress, TypeReference, VirtualAddress,
};

pub mod activation;
pub mod async_frames;
pub mod callers;
pub mod code_frames;
pub mod disassembly;
pub mod dispatch;
pub mod evaluation;
pub mod frames;
pub mod holdings;
pub mod inspection;
pub mod interpreted;
pub mod interpreted_values;
pub mod interpreted_views;
pub mod memory;
pub mod presentation;
pub mod returns;
pub mod runtimes;
pub mod stack_start;
pub mod step_targets;
pub mod visualizers;

pub struct PublicStop {
    pub id: StopId,
    pub triggering_thread: Pid,
    pub reason: StopReason,
    pub presentations: BTreeMap<Pid, FramePresentation>,
    pub selected: ExecutionContext,
    pub selected_thread: Option<Pid>,
    pub selected_frames: BTreeMap<ExecutionContext, StackFrameId>,
    pub caches: StopCaches,
    pub returned: Option<returns::Returned>,
}

impl PublicStop {
    pub fn new(
        id: StopId,
        triggering_thread: Pid,
        reason: StopReason,
        presentations: BTreeMap<Pid, FramePresentation>,
    ) -> Self {
        Self {
            id,
            triggering_thread,
            reason,
            presentations,
            selected: ExecutionContext::Thread(triggering_thread),
            selected_thread: Some(triggering_thread),
            selected_frames: BTreeMap::new(),
            caches: StopCaches::default(),
            returned: None,
        }
    }

    pub fn reader(&self) -> Pid {
        self.selected_thread.unwrap_or(self.triggering_thread)
    }
}

pub fn selected_frame(stop: &PublicStop) -> StackFrameId {
    stop.selected_frames
        .get(&stop.selected)
        .copied()
        .unwrap_or(StackFrameId::INNERMOST)
}

#[derive(Default)]
pub struct StopCaches {
    pub activities: RefCell<BTreeMap<Pid, Option<crate::ThreadActivity>>>,
    pub labels: RefCell<Option<BTreeMap<Pid, Arc<[crate::ThreadLabel]>>>>,
    pub task_locators: RefCell<BTreeMap<crate::TaskId, u64>>,
    pub task_sets: RefCell<Option<runtimes::TaskSets>>,
    pub interpreted: interpreted::InterpretedCache,
    pub memory: crate::runtime_model::StopMemory,
}

impl StopCaches {
    pub fn after_memory_write(&mut self) {
        *self = Self::default();
    }

    pub fn after_register_write(&mut self) {
        *self = Self {
            task_locators: std::mem::take(&mut self.task_locators),
            memory: std::mem::take(&mut self.memory),
            ..Self::default()
        };
    }
}

static NEXT_STOP_ID: AtomicU64 = AtomicU64::new(1);

pub fn allocate_stop_id() -> Result<StopId> {
    #[allow(
        deprecated,
        reason = "try_update is not yet stable on the pinned toolchain"
    )]
    let issued = NEXT_STOP_ID
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            current.checked_add(1)
        })
        .ok()
        .and_then(|previous| previous.checked_add(1));
    let issued = issued.ok_or_else(|| Error::internal("stop identifiers are exhausted"))?;
    Ok(StopId::new(issued))
}

/// Read-only view of the threads belonging to a stopped process or core dump.
pub trait ThreadSet {
    fn contains(&self, pid: Pid) -> bool;
    fn is_stopped(&self, pid: Pid) -> bool;
    fn reason(&self, pid: Pid) -> Option<&StopReason>;
    fn stack_start(&self, pid: Pid) -> Option<u64>;
    fn pids(&self) -> Vec<Pid>;
    fn live_pids(&self) -> BTreeSet<Pid>;
    fn stopped_pids(&self) -> Vec<Pid>;
}

/// Checks whether a higher-priority run-control request is waiting to preempt
/// a long-running view or expression evaluation.
pub trait InterruptSource {
    fn is_interrupted(&self) -> bool;
}

/// Interrupt source for post-mortem targets (never preempted).
pub struct NeverInterrupted;

impl InterruptSource for NeverInterrupted {
    fn is_interrupted(&self) -> bool {
        false
    }
}

pub static NEVER_INTERRUPTED: NeverInterrupted = NeverInterrupted;

/// Disjoint borrow of per-process inspection state (present whenever a target
/// process or core dump is loaded).
#[derive(Clone, Copy)]
pub struct ProcessView<'a> {
    pub tgid: ProcessId,
    pub main_thread: Pid,
    pub loaded_module: LoadedModule,
    pub unfollowed_exec: Option<&'a str>,
    pub stop: Option<&'a PublicStop>,
    pub threads: &'a dyn ThreadSet,
    pub breakpoints: &'a BTreeMap<VirtualAddress, BreakpointSite>,
    pub user_breakpoints: &'a [Breakpoint],
    pub holdings: &'a RefCell<holdings::HoldingNumbers>,
    pub inspectors: Option<&'a Inspectors>,
    pub entered_new_task: bool,
}

impl<'a> ProcessView<'a> {
    pub fn validate_process(&self, requested: ProcessId) -> Result<()> {
        if self.tgid == requested {
            Ok(())
        } else {
            Err(Error::NotRunning)
        }
    }

    pub fn validate_public_stop(&self, requested: Option<StopId>) -> Result<&'a PublicStop> {
        match (self.stop, requested) {
            (Some(current), Some(requested)) if current.id == requested => Ok(current),
            (Some(_), Some(_)) => Err(Error::StaleStop),
            (Some(current), None) => Ok(current),
            (None, _) => Err(Error::NotStopped),
        }
    }

    pub fn validate_image_current(&self) -> Result<()> {
        if let Some(reason) = self.unfollowed_exec {
            return Err(backend_error(TargetError::UnsupportedExec(
                reason.to_owned(),
            )));
        }

        Ok(())
    }

    pub fn memory_thread(&self) -> Pid {
        if self.threads.is_stopped(self.main_thread) {
            return self.main_thread;
        }
        self.threads
            .stopped_pids()
            .into_iter()
            .next()
            .unwrap_or(self.main_thread)
    }

    pub fn validate_stopped_thread(&self, pid: Pid) -> Result<()> {
        if !self.threads.contains(pid) {
            return Err(Error::UnknownThread(pid));
        }
        if self.threads.is_stopped(pid) {
            Ok(())
        } else {
            Err(Error::NotStopped)
        }
    }

    pub fn runtime_breakpoint_address(
        &self,
        location: &BreakpointLocation,
    ) -> Result<Option<VirtualAddress>> {
        match location.address() {
            Some(TrapAddress::Image(address)) => {
                self.loaded_module.virtual_address(address).map(Some)
            }
            Some(TrapAddress::Virtual(address)) => Ok(Some(address)),
            None => Ok(None),
        }
    }

    pub fn breakpoint_code_instances(
        &self,
        address: VirtualAddress,
    ) -> Result<BTreeSet<CodeInstanceId>> {
        let Some(site) = self.breakpoints.get(&address) else {
            return Ok(BTreeSet::new());
        };

        let mut instances = BTreeSet::new();
        for id in site.owners.iter().filter_map(|owner| match owner {
            BreakpointOwner::User(id) => Some(*id),
            BreakpointOwner::Plan(_)
            | BreakpointOwner::Loader
            | BreakpointOwner::Runtime
            | BreakpointOwner::StackMove
            | BreakpointOwner::InterpretedMove
            | BreakpointOwner::Resolver
            | BreakpointOwner::InspectorHook => None,
        }) {
            let Some(breakpoint) = self
                .user_breakpoints
                .iter()
                .find(|breakpoint| breakpoint.id == id)
            else {
                continue;
            };

            for resolved in breakpoint.locations.iter() {
                if self.runtime_breakpoint_address(&resolved.location)? == Some(address) {
                    instances.extend(resolved.code_instances.iter().copied());
                }
            }
        }

        Ok(instances)
    }
}

/// Transient, zero-allocation borrow of everything needed to inspect a target
/// (live stopped process or post-mortem core dump).
pub struct TargetView<'a, P: TargetRead> {
    pub ptrace: &'a P,
    pub main: &'a MainProgram,
    pub modules: &'a BTreeMap<ModuleId, RuntimeModule>,
    pub code_copies: &'a BTreeMap<(u64, u64), CodeCopy>,
    pub views: &'a presentation::Views,
    pub runtime_models: &'a runtimes::RuntimeCache,
    pub signals: &'a SignalPolicies,
    pub revision: u64,
    pub process: Option<ProcessView<'a>>,
    pub interrupt: &'a dyn InterruptSource,
}

impl<P: TargetRead> Clone for TargetView<'_, P> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<P: TargetRead> Copy for TargetView<'_, P> {}

impl<'a, P: TargetRead> TargetView<'a, P> {
    pub fn process(&self) -> Result<&ProcessView<'a>> {
        self.process.as_ref().ok_or(Error::NotRunning)
    }

    pub fn stopped_process(&self, stop_id: StopId, pid: Pid) -> Result<&ProcessView<'a>> {
        let process = self.process()?;
        process.validate_public_stop(Some(stop_id))?;
        process.validate_stopped_thread(pid)?;
        process.validate_image_current()?;
        Ok(process)
    }

    pub fn stopped_inferior(&self, stop_id: StopId, pid: Pid) -> Result<&ProcessView<'a>> {
        self.stopped_process(stop_id, pid)
    }

    pub fn stopped_root(
        &self,
        stop_id: StopId,
        root: &frames::StackRoot,
    ) -> Result<&ProcessView<'a>> {
        self.stopped_process(stop_id, root.reader())
    }

    pub fn is_interrupted(&self) -> bool {
        self.interrupt.is_interrupted()
    }

    pub fn module_of(&self, ty: TypeReference) -> Option<&'a RuntimeModule> {
        self.modules
            .values()
            .find(|module| module.loaded.image == ty.image)
    }

    pub fn pointer_size(&self) -> u8 {
        self.main.image.target().pointer_width.bytes()
    }

    pub fn unwind_modules(&self, process: &ProcessView<'_>) -> Vec<UnwindModule<'a>> {
        let main = UnwindModule {
            loaded: process.loaded_module,
            image: &self.main.image,
            unwind: self.main.unwind.as_ref(),
        };

        std::iter::once(main)
            .chain(
                self.modules
                    .values()
                    .filter(|module| module.loaded.id != process.loaded_module.id)
                    .map(|module| UnwindModule {
                        loaded: module.loaded,
                        image: &module.image,
                        unwind: module.unwind.as_ref(),
                    }),
            )
            .collect()
    }

    pub fn loaded_module(&self) -> Result<LoadedModule> {
        self.process().map(|process| process.loaded_module)
    }

    pub fn loaded_modules(&self) -> Result<LoadedModuleSnapshot> {
        self.process()?;
        Ok(LoadedModuleSnapshot {
            revision: self.revision,
            modules: self
                .modules
                .values()
                .map(|module| LoadedModuleRecord {
                    module: module.loaded,
                    path: Arc::new(module.image.path().to_owned()),
                })
                .collect::<Vec<_>>()
                .into(),
            main: self.main.id,
        })
    }

    pub fn loaded_scripts(&self) -> Arc<[Arc<str>]> {
        self.process
            .and_then(|process| process.inspectors)
            .map(Inspectors::loaded_scripts)
            .unwrap_or_default()
    }

    pub fn stopped_selection(&self) -> Result<StoppedSelection> {
        let process = self.process()?;
        let stop = process.stop.ok_or(Error::NotStopped)?;
        Ok(StoppedSelection {
            process: process.tgid,
            stop: stop.id,
            execution: stop.selected,
            frame: selected_frame(stop),
            interpreted: false,
        })
    }

    pub fn copy_modules(&self) -> BTreeSet<ModuleId> {
        self.code_copies
            .values()
            .filter_map(|copy| match *copy {
                CodeCopy::Of { module, .. } => Some(module),
                CodeCopy::Runtime { .. } | CodeCopy::None => None,
            })
            .collect()
    }

    pub fn generated_code_modules(&self) -> BTreeSet<ModuleId> {
        self.code_copies
            .values()
            .filter_map(|copy| match *copy {
                CodeCopy::Runtime { module } => Some(module),
                CodeCopy::Of { .. } | CodeCopy::None => None,
            })
            .collect()
    }

    pub fn describe_address(
        &self,
        stop_id: StopId,
        address: VirtualAddress,
    ) -> Result<AddressDescription> {
        let process = self.process()?;
        process.validate_public_stop(Some(stop_id))?;
        process.validate_image_current()?;
        let modules = self.unwind_modules(process);
        Ok(describe_address_in_modules(&modules, address))
    }
}

pub fn describe_address_in_modules(
    modules: &[UnwindModule<'_>],
    address: VirtualAddress,
) -> AddressDescription {
    AddressDescription {
        address,
        module: unwind_module_for(modules, address).map(|(module, image_address)| ModuleAddress {
            module: module.loaded.id,
            path: module.image.path_arc(),
            image: module.image.describe(image_address),
        }),
    }
}
