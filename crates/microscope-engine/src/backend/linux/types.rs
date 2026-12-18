use super::super::{ControllerMessage, FileIdentity};
use super::debug_registers::DebugRegisterPlan;
use super::run_phase::{RunPhase, StopBarrier};
use super::signals::{Signal, WaitEvent};
use super::tls::{CLibrary, TlsModule};
use super::trap::{AtTrap, Lift, Trap, TrapEvent};
use crate::debug_info::{DwarfVariableInfo, UnwindInfo};
use crate::inspect::activation::{Activation, StackPosition};
use crate::protocol::{
    Breakpoint, BreakpointId, ExecutionId, ExitStatus, FrameScopeEvidence, Reply, ResumeScope,
    StepKind, StopReason, WatchAccess, Watchpoint, WatchpointId,
};
use crate::{
    CodeInstanceId, Error, LoadedModule, ModuleImage, Result, SourceLocation, UnwindTermination,
    VirtualAddress,
};
use nix::errno::Errno;
use nix::unistd::Pid;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use tokio::sync::mpsc;

use super::{
    LINUX_SESSION_ACTIVE, awaits, backend_error, catchpoints, debug_thread_id, loops, new_task,
    returns, stack_watches, sub_engines, wait_hub,
};

/// Process-wide lease ensuring only one tracer thread runs `waitpid(-1)` at a time,
/// since concurrent `waitpid(-1)` loops would steal wait events from each other.
pub struct SessionLease {
    pub(super) owns_global_lease: bool,
}

impl SessionLease {
    pub(super) fn acquire() -> Result<Self> {
        LINUX_SESSION_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| backend_error(LinuxError::SessionActive))?;
        Ok(Self {
            owns_global_lease: true,
        })
    }

    pub const fn detached() -> Self {
        Self {
            owns_global_lease: false,
        }
    }
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        if !self.owns_global_lease {
            return;
        }

        assert!(
            LINUX_SESSION_ACTIVE.swap(false, Ordering::AcqRel),
            "Linux tracing session lease was active"
        );
    }
}

#[derive(Clone)]
pub struct BreakpointSite {
    pub saved: crate::arch::SavedTrap,
    pub trap: Trap,
    pub owners: BTreeSet<BreakpointOwner>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BreakpointOwner {
    User(BreakpointId),
    Plan(ExecutionId),

    Loader,

    Runtime,

    StackMove,

    InterpretedMove,

    Resolver,

    InspectorHook,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeThreadState {
    Starting,
    Running,
    StopRequested,
    Stopped,
    Exiting,
}

#[derive(Debug, Clone)]
pub(super) enum ExpectedStop {
    InitialExec,

    /// A process launched through its exec, which has not happened yet.
    AdoptedExec,
    InitialAttach,
    None,
    UserStep {
        kind: StepKind,
    },
}

pub struct TraceThread {
    pub state: NativeThreadState,
    pub(super) expected: ExpectedStop,
    pub(super) pending_signal: Option<PendingSignal>,

    pub(super) held_signal: Option<PendingSignal>,
    pub reason: Option<StopReason>,
    pub(super) trap: AtTrap,

    pub(super) retrap: Option<VirtualAddress>,
    pub(super) debugger_stop_pending: bool,

    pub(super) armed: Option<u64>,

    pub(super) watch_hits: BTreeMap<WatchpointId, u64>,

    pub call: catchpoints::CallPosition,

    pub(super) stepping_call: bool,

    pub(super) name: Option<Arc<str>>,

    pub(super) stack_start: Option<u64>,
}

impl TraceThread {
    pub(super) const fn starting(expected: ExpectedStop) -> Self {
        Self {
            state: NativeThreadState::Starting,
            expected,
            pending_signal: None,
            held_signal: None,
            reason: None,
            trap: AtTrap::Clear,
            retrap: None,
            debugger_stop_pending: false,
            armed: None,
            watch_hits: BTreeMap::new(),
            call: catchpoints::CallPosition::Outside,
            stepping_call: false,
            name: None,
            stack_start: None,
        }
    }

    pub(super) const fn holds_siblings(&self) -> bool {
        self.trap.repairing().is_some() || self.retrap.is_some()
    }
}

#[derive(Default)]
pub struct WatchState {
    pub(super) plan: DebugRegisterPlan,
    pub(super) generation: u64,
    pub watchpoints: BTreeMap<WatchpointId, WatchRecord>,
}

pub struct WatchRecord {
    pub watchpoint: Watchpoint,
    pub(super) frame: Option<FrameScopeEvidence>,

    pub(super) observed: Option<Arc<[u8]>>,

    pub(super) value: Option<Arc<str>>,
    pub(super) code: Option<VirtualAddress>,

    pub(super) task: Option<stack_watches::TaskWatch>,
}

#[derive(Clone, Copy)]
pub(super) struct PendingSignal {
    pub(super) signal: Signal,
    pub(super) code: i32,
    pub(super) sender: Option<i32>,
    pub(super) fault_address: Option<u64>,
}

#[derive(Clone, Copy)]
pub struct SignalMetadata {
    pub code: i32,
    pub sender: Option<i32>,

    pub fault_address: Option<u64>,
}

impl fmt::Debug for PendingSignal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingSignal")
            .field("signal", &self.signal)
            .field("code", &self.code)
            .field("sender", &self.sender)
            .field("fault_address", &HexAddress(self.fault_address))
            .finish()
    }
}

impl fmt::Debug for SignalMetadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignalMetadata")
            .field("code", &self.code)
            .field("sender", &self.sender)
            .field("fault_address", &HexAddress(self.fault_address))
            .finish()
    }
}

pub(super) struct HexAddress(Option<u64>);

impl fmt::Debug for HexAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(address) => write!(f, "Some({address:#x})"),
            None => f.write_str("None"),
        }
    }
}

#[derive(Debug)]
pub(super) struct RawStopRecord {
    pub(super) status: String,
    pub(super) siginfo: std::result::Result<SignalMetadata, Errno>,
}

#[derive(Debug)]
pub(super) enum ClassifiedStop {
    ThreadStart,
    SignalDelivery(PendingSignal),
    GroupStop(Signal),
    Breakpoint(VirtualAddress),
    Watch(BTreeSet<WatchpointId>),
    Trace {
        /// Watchpoints hit by the stepped instruction.
        watch: BTreeSet<WatchpointId>,
    },
    DebuggerRequested,

    RemovedTrap,

    CarriedTrap,

    ProgramTrap(VirtualAddress),

    Superseded,
    Unclassifiable(RawStopRecord),
}

#[derive(Debug, Clone, Default)]
pub(super) struct StepStart {
    pub(super) module: Option<LoadedModule>,
    pub(super) source: Option<SourceLocation>,
    pub(super) code_instance: Option<CodeInstanceId>,
    pub(super) physical_instance: Option<CodeInstanceId>,
    pub(super) activation: Option<Activation>,

    pub(super) stack_pointer: Option<StackPosition>,

    pub(super) returned_to: Option<Activation>,

    pub(super) running_on: bool,
    pub(super) plan_addresses: BTreeSet<VirtualAddress>,

    pub(super) targets: BTreeSet<VirtualAddress>,

    pub(super) standing: Option<VirtualAddress>,
    pub(super) epilogue_traversal: Option<EpilogueTraversal>,
    pub(super) return_traversal: Option<ReturnTraversal>,

    pub(super) resume_guard: Option<ResumeGuard>,

    pub(super) into_call: Option<VirtualAddress>,

    pub(super) call_return: Option<(VirtualAddress, StackPosition)>,

    pub(super) enters_runtime: bool,

    pub(super) panic_guards: BTreeSet<VirtualAddress>,

    /// Where exceptions through the step's frame or its callers land.
    pub(super) landing_pads: BTreeSet<VirtualAddress>,

    /// The landing pad with no line the step reached; it goes on from there
    /// as a step over in the pad's frame.
    pub(super) went_on_from_pad: Option<VirtualAddress>,

    pub(super) following: bool,

    pub(super) escape: BTreeSet<VirtualAddress>,

    pub(super) loops: Option<loops::StepLoops>,

    pub(super) returning: Option<returns::Returning>,

    pub(super) returned: Option<returns::Returned>,

    pub(super) new_task: Option<new_task::NewTask>,

    pub(super) awaiting: Option<awaits::AwaitStep>,

    pub(super) dropped: Option<awaits::RunningFuture>,

    pub(super) judged_by_trap: Option<VirtualAddress>,
}

impl StepStart {
    pub(super) fn plan_sites(&self) -> BTreeSet<VirtualAddress> {
        let starters = match &self.new_task {
            Some(new_task::NewTask::Watching(starters)) => starters.keys().copied().collect(),
            _ => Vec::new(),
        };

        self.plan_addresses
            .iter()
            .chain(&self.panic_guards)
            .chain(&self.landing_pads)
            .chain(&self.targets)
            .chain(&starters)
            .copied()
            .collect()
    }

    pub(super) fn owns_plan_site(&self, address: VirtualAddress) -> bool {
        self.plan_addresses.contains(&address)
            || self.panic_guards.contains(&address)
            || self.landing_pads.contains(&address)
            || self.targets.contains(&address)
            || self.escape.contains(&address)
            || self
                .resume_guard
                .is_some_and(|guard| guard.address == address)
            || self
                .new_task
                .as_ref()
                .is_some_and(|task| task.owns(address))
    }
}

pub(super) const fn steps_instructions(kind: StepKind) -> bool {
    matches!(kind, StepKind::Instruction | StepKind::OverInstruction)
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ResumeGuard {
    pub(super) address: VirtualAddress,
    pub(super) stack: StackPosition,

    pub(super) call: bool,
}

#[derive(Debug, Clone)]
pub(super) struct ReturnTraversal {
    pub(super) return_address: VirtualAddress,

    pub(super) guarded_activation: Activation,
    pub(super) retire_return_after_repair: bool,
}

#[derive(Debug, Clone)]
pub(super) struct EpilogueTraversal {
    pub(super) return_address: VirtualAddress,
    pub(super) completion_addresses: BTreeSet<VirtualAddress>,
    pub(super) retire_return_after_repair: bool,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Resume {
    Continue,
    Step,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StepOwner {
    pub(super) thread: Pid,

    pub(super) task: Option<crate::TaskId>,
}

#[derive(Debug, Clone)]
pub(super) enum ActiveKind {
    Launch,
    Continue,
    Step {
        owner: StepOwner,
        kind: StepKind,

        requested: StepKind,
        start: Box<StepStart>,

        progress_owed: bool,
    },

    RuntimeStep {
        owner: StepOwner,
        kind: StepKind,
        runtime: crate::RuntimeId,

        number: u64,
    },

    RuntimeAssignment {
        thread: Pid,
        runtime: crate::RuntimeId,
        number: u64,
    },
}

pub struct ActiveExecution {
    pub id: ExecutionId,
    pub(super) kind: ActiveKind,
    pub(super) scope: ResumeScope,
    pub(super) resume_threads: BTreeSet<Pid>,
}

pub(super) enum Edit {
    InspectorCleanup,

    InspectorPaused,

    InspectorAssigned,
    AddBreakpoint {
        spec: crate::BreakpointSpec,
        options: Box<crate::BreakpointOptions>,
        reply: Reply<Breakpoint>,
    },
    SetBreakpointEnabled {
        id: BreakpointId,
        enabled: bool,
        reply: Reply<Breakpoint>,
    },
    RemoveBreakpoint {
        id: BreakpointId,
        reply: Reply<Breakpoint>,
    },
    RemoveAllBreakpoints {
        reply: Reply<Arc<[Breakpoint]>>,
    },
    AddWatchpoint {
        spec: crate::WatchpointSpec,
        access: WatchAccess,
        options: crate::WatchpointOptions,
        reply: Reply<Watchpoint>,
    },
    SetWatchpointEnabled {
        id: WatchpointId,
        enabled: bool,
        reply: Reply<Watchpoint>,
    },
    RemoveWatchpoint {
        id: WatchpointId,
        reply: Reply<Watchpoint>,
    },
    RemoveAllWatchpoints {
        reply: Reply<Arc<[Watchpoint]>>,
    },
    SetExceptionStops {
        stops: crate::ExceptionStops,
        reply: Reply<crate::ExceptionStops>,
    },
    AddCatchpoint {
        id: Option<crate::CatchpointId>,
        calls: Arc<[crate::syscalls::SyscallId]>,
        phase: crate::CatchPhase,
        condition: Option<crate::Condition>,
        reply: Reply<crate::Catchpoint>,
    },
    RemoveCatchpoint {
        id: crate::CatchpointId,
        reply: Reply<crate::Catchpoint>,
    },

    RefreshModules,

    FollowStacks,

    FollowInterpreted,
    ArmAgents,

    ReturnToRuntime {
        pid: Pid,
    },
    AgentReport {
        runtime: crate::RuntimeId,
        generation: u64,
        failure: Option<Arc<str>>,
    },
}

#[derive(Debug, Clone, Copy)]
pub(super) struct VforkWindow {
    pub(super) child: Pid,

    pub(super) resumed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Tracked {
    Retired,

    Vanished,

    Unseized,

    EarlyStop(WaitEvent),

    ForkChild {
        sites: Vec<(VirtualAddress, crate::arch::SavedTrap)>,
        vfork: bool,
    },

    Killed,

    HandedOver,
}

pub struct Inferior {
    pub(super) origin: InferiorOrigin,
    pub tgid: Pid,
    pub(super) loaded_module: LoadedModule,
    pub threads: BTreeMap<Pid, TraceThread>,

    pub(super) tracked: BTreeMap<Pid, Tracked>,

    pub(super) observer: bool,

    pub(super) vfork_windows: BTreeMap<Pid, VforkWindow>,
    pub(super) waiter: Option<Waiter>,
    pub run: RunPhase,
    pub(super) next_execution: u64,

    pub(super) unfollowed_exec: Option<String>,

    pub(super) terminating: Option<Terminating>,

    pub(super) raw_exit_code: Option<i32>,

    pub(super) traps: sub_engines::ProcessTraps,
    pub(super) steps: sub_engines::ProcessSteps,
    pub(super) runtimes: sub_engines::ProcessRuntimes,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Terminating {
    pub(super) signal: Signal,
    pub(super) delivered: bool,
}

impl Inferior {
    pub(super) fn new(
        origin: InferiorOrigin,
        tgid: Pid,
        loaded_module: LoadedModule,
        threads: BTreeMap<Pid, TraceThread>,
        waiter: Option<Waiter>,
        run: RunPhase,
    ) -> Self {
        Self {
            origin,
            tgid,
            loaded_module,
            threads,
            tracked: BTreeMap::new(),
            observer: false,
            vfork_windows: BTreeMap::new(),
            waiter,
            run,
            next_execution: 0,
            unfollowed_exec: None,
            terminating: None,
            raw_exit_code: None,
            traps: sub_engines::ProcessTraps::default(),
            steps: sub_engines::ProcessSteps::default(),
            runtimes: sub_engines::ProcessRuntimes::default(),
        }
    }

    /// On Linux, a thread-group leader that exits while worker threads remain alive stays
    /// as a zombie until all siblings exit; treat it as settled so all-stop barriers finish.
    pub(super) fn exited_leader(&self, pid: Pid, thread: &TraceThread) -> bool {
        pid == self.tgid
            && matches!(thread.state, NativeThreadState::Exiting)
            && self.threads.len() > 1
    }

    pub(super) fn settled(&self, pid: Pid, thread: &TraceThread) -> bool {
        matches!(thread.state, NativeThreadState::Stopped) || self.exited_leader(pid, thread)
    }

    /// Defers pending signals while repairing a trap, stepping, or resuming a single thread
    /// so signal delivery cannot hijack the step or execute a handler while a trap is lifted.
    pub(super) fn holds_signals(&self, thread: &TraceThread, expected: &ExpectedStop) -> bool {
        thread.holds_siblings()
            || matches!(expected, ExpectedStop::UserStep { .. })
            || self.run.execution().is_some_and(|active| {
                matches!(active.kind, ActiveKind::Step { .. })
                    || matches!(active.scope, ResumeScope::Thread(_))
            })
    }

    pub(super) fn repairing(&self) -> Option<(Pid, VirtualAddress)> {
        self.threads
            .iter()
            .find_map(|(&pid, thread)| thread.trap.repairing().map(|at| (pid, at)))
    }

    pub(super) fn next_repair(&self) -> Option<(Pid, VirtualAddress)> {
        let active = self.run.execution()?;
        active
            .resume_threads
            .iter()
            .filter_map(|&pid| {
                let thread = self.threads.get(&pid)?;
                let AtTrap::MustStepOver { at } = thread.trap else {
                    return None;
                };
                matches!(thread.state, NativeThreadState::Stopped).then_some((at, pid))
            })
            .min()
            .map(|(at, pid)| (pid, at))
    }

    pub(super) fn vfork_child_runs(&self) -> bool {
        self.vfork_windows.values().any(|window| window.resumed)
    }

    pub(super) fn repair_under_way(&self) -> bool {
        self.repairing().is_some()
            || self
                .traps
                .breakpoints
                .values()
                .any(|site| site.trap == Trap::Lifted(Lift::Repair))
    }

    pub(super) fn trap_event(&mut self, pid: Pid, event: TrapEvent) -> Result<()> {
        let thread = self.thread_mut(pid)?;
        thread.trap = thread.trap.on(event).map_err(|transition| {
            backend_error(LinuxError::UnexpectedWait(format!(
                "thread {pid} at a trap: {transition}"
            )))
        })?;
        Ok(())
    }

    pub(super) fn memory_thread(&self) -> Pid {
        let stopped = |thread: &TraceThread| matches!(thread.state, NativeThreadState::Stopped);
        if self.threads.get(&self.tgid).is_some_and(stopped) {
            return self.tgid;
        }

        self.threads
            .iter()
            .find_map(|(&pid, thread)| stopped(thread).then_some(pid))
            .unwrap_or(self.tgid)
    }

    pub(super) fn thread(&self, pid: Pid) -> Result<&TraceThread> {
        self.threads
            .get(&pid)
            .ok_or_else(|| Error::UnknownThread(debug_thread_id(pid)))
    }

    pub(super) fn thread_mut(&mut self, pid: Pid) -> Result<&mut TraceThread> {
        self.threads
            .get_mut(&pid)
            .ok_or_else(|| Error::UnknownThread(debug_thread_id(pid)))
    }

    pub(super) fn forget_thread(&mut self, pid: Pid, status: &ExitStatus) {
        if let Some(active) = self.run.execution_mut() {
            active.resume_threads.remove(&pid);
        }

        if let Some(stop) = self.run.stop_mut() {
            stop.presentations.remove(&pid);
            if stop.selected_thread == Some(pid) {
                stop.selected_thread = None;
            }
        }

        let others = || self.threads.iter().filter(|&(&other, _)| other != pid);
        let replacement = others()
            .find(|(_, thread)| matches!(thread.state, NativeThreadState::Stopped))
            .or_else(|| others().next())
            .map(|(&pid, _)| pid);
        if let Some(barrier) = self.run.barrier_mut()
            && let Some(replacement) = replacement
        {
            barrier.thread_exited(pid, replacement, status);
        }
    }

    pub(super) fn take_pending_edits(&mut self) -> Vec<Edit> {
        self.run
            .barrier_mut()
            .map(StopBarrier::take_edits)
            .unwrap_or_default()
    }

    pub(super) fn inherited_sites(&self) -> Vec<(VirtualAddress, crate::arch::SavedTrap)> {
        let mut sites = self.traps.former_sites.clone();
        sites.extend(
            self.traps
                .breakpoints
                .iter()
                .map(|(&address, site)| (address, site.saved)),
        );
        sites.into_iter().collect()
    }
}

pub struct Waiter {
    pub(super) thread: Option<WaiterThread>,

    pub(super) hub: Option<wait_hub::HubEdge>,
}

pub(super) struct WaiterThread {
    pub(super) stop: Arc<AtomicBool>,
    pub(super) handle: JoinHandle<()>,
}

impl Waiter {
    pub const fn external() -> Self {
        Self {
            thread: None,
            hub: None,
        }
    }

    pub(super) fn failed(&self) -> bool {
        self.hub.as_ref().is_some_and(wait_hub::HubEdge::failed)
    }

    pub(super) fn stop_and_join(self, mut serve: impl FnMut()) -> Result<()> {
        if let Some(hub) = self.hub {
            hub.stop_and_join(&mut serve);
        }

        let Some(thread) = self.thread else {
            return Ok(());
        };

        thread.stop.store(true, Ordering::Release);
        thread.handle.thread().unpark();
        while !thread.handle.is_finished() {
            serve();
            thread::sleep(std::time::Duration::from_millis(1));
        }

        thread
            .handle
            .join()
            .map_err(|_| Error::BackendThreadPanicked)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InferiorOrigin {
    Launched,
    Attached,

    LaunchedByExec,
}

impl InferiorOrigin {
    pub(super) const fn owned(self) -> bool {
        matches!(self, Self::Launched | Self::LaunchedByExec)
    }

    pub(super) const fn seized(self) -> bool {
        matches!(self, Self::Attached | Self::LaunchedByExec)
    }
}

#[derive(Clone)]
pub struct MainProgram {
    pub(crate) id: crate::ModuleId,

    pub(crate) variables: Arc<DwarfVariableInfo>,
    pub(crate) executable: Arc<PathBuf>,
    pub(crate) identity: FileIdentity,

    pub(crate) c_library: CLibrary,
    pub(crate) image: Arc<ModuleImage>,
    pub(crate) unwind: Arc<dyn UnwindInfo>,
}

impl MainProgram {
    pub(super) fn loaded(&self, load_bias: crate::LoadBias) -> LoadedModule {
        LoadedModule {
            id: self.id,
            image: self.image.id(),
            load_bias,
            window: None,
        }
    }
}

pub struct RuntimeModule {
    pub(crate) loaded: LoadedModule,
    pub(crate) image: Arc<ModuleImage>,
    pub(crate) unwind: Arc<dyn UnwindInfo>,
    pub(crate) variables: Arc<DwarfVariableInfo>,

    pub(crate) tls: Option<TlsModule>,
}

#[derive(Debug, thiserror::Error)]
pub enum LinuxError {
    #[error("system tracing operation failed: {0}")]
    System(#[from] nix::Error),

    #[error("failed to parse executable object: {0}")]
    Object(#[from] object::Error),

    #[error("unexpected wait status: {0}")]
    UnexpectedWait(String),

    #[error("could not determine load bias for {0}")]
    LoadBias(PathBuf),

    #[error("invalid process mapping: {0}")]
    InvalidMapping(String),

    #[error("{0} is malformed")]
    ProcFile(String),

    #[error("dynamic-loader rendezvous is malformed: {0}")]
    LoaderRendezvous(String),

    #[error("another Linux tracing session is already active in this process")]
    SessionActive,

    #[error("the target's thread list did not stabilize while attaching")]
    AttachThreadsUnstable,

    #[error("unsupported clone created a different thread group {0}")]
    UnsupportedClone(i32),

    #[error("floating-point register reads are unsupported by this tracing effect")]
    UnsupportedFloatingRegisters,

    #[error("only general registers can be changed")]
    UnsupportedRegisterWrite,

    #[error("{0}")]
    UnsupportedExec(String),

    #[error("could not determine the caller frame: {0}")]
    CallerUnavailable(UnwindTermination),

    #[error("breakpoint site {0} was not found")]
    BreakpointSiteMissing(VirtualAddress),

    #[error("breakpoint site {0} did not have the expected owner")]
    BreakpointOwnerMissing(VirtualAddress),

    #[error("logical breakpoint identifiers were exhausted")]
    BreakpointIdExhausted,

    #[error("watchpoint identifiers were exhausted")]
    WatchpointIdExhausted,

    #[error("watchpoint arming failed ({cause}) and rollback also failed ({recovery})")]
    WatchpointArmRecovery { cause: String, recovery: String },

    #[error("loaded module identifiers were exhausted")]
    ModuleIdExhausted,

    #[error("module image identifiers were exhausted")]
    ModuleImageIdExhausted,

    #[error("breakpoint installation failed ({cause}) and rollback also failed ({recovery})")]
    BreakpointInstallRecovery { cause: String, recovery: String },

    #[error("breakpoint removal failed ({cause}) and rollback also failed ({recovery})")]
    BreakpointRemoveRecovery { cause: String, recovery: String },

    #[error("resume failed ({cause}) and recovery also failed ({recovery})")]
    ResumeRecovery { cause: String, recovery: String },

    #[error("logical memory read of {size} bytes exceeds the {maximum}-byte limit")]
    MemoryReadTooLarge { size: usize, maximum: usize },

    #[error("target memory is inaccessible at {address}")]
    MemoryInaccessible { address: VirtualAddress },

    #[error(
        "target memory is inaccessible at {address} (looks like an unrelocated PIE offset; runtime address is {relocated})"
    )]
    UnrelocatedAddressBreakpoint {
        address: VirtualAddress,
        relocated: VirtualAddress,
    },

    #[error("the core dump does not describe thread {0}")]
    UnknownCoreThread(i32),

    #[error("the core dump saved no floating-point registers for thread {0}")]
    CoreFloatingRegistersUnsaved(i32),

    #[error("the process exited before its first stop: {0:?}")]
    ExitedBeforeStop(ExitStatus),

    #[error("the process executed a program other than {}", .0.display())]
    ExecutedAnotherProgram(PathBuf),

    #[error(
        "the inferior replaced its program with {}, which microscope cannot load: {reason}",
        path.display()
    )]
    ProgramUnreadable { path: PathBuf, reason: String },
}

pub struct MessageInbox {
    pub messages: RefCell<mpsc::Receiver<ControllerMessage>>,
    pub pending: RefCell<VecDeque<ControllerMessage>>,
}

impl MessageInbox {
    pub(super) fn drain(&self) {
        let mut messages = self.messages.borrow_mut();
        let mut pending = self.pending.borrow_mut();
        while let Ok(message) = messages.try_recv() {
            pending.push_back(message);
        }
    }
}

impl crate::inspect::InterruptSource for MessageInbox {
    fn is_interrupted(&self) -> bool {
        self.drain();
        self.pending
            .borrow()
            .iter()
            .any(ControllerMessage::preempts_inspection)
    }
}

impl crate::inspect::ThreadSet for BTreeMap<Pid, TraceThread> {
    fn contains(&self, pid: Pid) -> bool {
        self.contains_key(&pid)
    }

    fn is_stopped(&self, pid: Pid) -> bool {
        self.get(&pid)
            .is_some_and(|thread| matches!(thread.state, NativeThreadState::Stopped))
    }

    fn reason(&self, pid: Pid) -> Option<&StopReason> {
        self.get(&pid).and_then(|thread| thread.reason.as_ref())
    }

    fn stack_start(&self, pid: Pid) -> Option<u64> {
        self.get(&pid).and_then(|thread| thread.stack_start)
    }

    fn pids(&self) -> Vec<Pid> {
        self.keys().copied().collect()
    }

    fn live_pids(&self) -> BTreeSet<Pid> {
        self.iter()
            .filter(|(_, thread)| !matches!(thread.state, NativeThreadState::Exiting))
            .map(|(&pid, _)| pid)
            .collect()
    }

    fn stopped_pids(&self) -> Vec<Pid> {
        self.iter()
            .filter(|(_, thread)| matches!(thread.state, NativeThreadState::Stopped))
            .map(|(&pid, _)| pid)
            .collect()
    }
}
