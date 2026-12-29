use super::debug_registers::DebugRegisterPlan;
use super::run_phase::{RunPhase, StopBarrier};
use super::signals::Signal;
use super::tls::{CLibrary, TlsModule};
use super::trap::{AtTrap, Lift, Trap, TrapEvent};
use crate::backend::{ControllerMessage, FileIdentity};
use crate::debug_info::{DwarfVariableInfo, UnwindInfo};
use crate::inspect::activation::{Activation, StackPosition};
use crate::protocol::{
    Breakpoint, BreakpointId, ExecutionId, ExitStatus, FrameScopeEvidence, Reply, ResumeScope,
    StepKind, StopReason, WatchAccess, Watchpoint, WatchpointId,
};
use crate::target::errno::TargetErrno as Errno;
use crate::target::events::WaitEvent;
use crate::target::traits::Waiter;
use crate::{
    CodeInstanceId, Error, LoadedModule, ModuleImage, ProcessId, Result, SourceLocation,
    ThreadId as Pid, UnwindTermination, VirtualAddress,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::sync::mpsc;

use super::{
    SESSION_ACTIVE, awaits, backend_error, catchpoints, loops, new_task, returns, stack_watches,
    sub_engines,
};

/// Process-wide lease ensuring only one tracer thread runs `waitpid(-1)` at a time,
/// since concurrent `waitpid(-1)` loops would steal wait events from each other.
pub struct SessionLease {
    pub(crate) owns_global_lease: bool,
}

impl SessionLease {
    #[allow(
        dead_code,
        reason = "only acquired by the Linux waitpid(-1) tracer thread"
    )]
    pub fn acquire() -> Result<Self> {
        SESSION_ACTIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| backend_error(TargetError::SessionActive))?;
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
            SESSION_ACTIVE.swap(false, Ordering::AcqRel),
            "tracing session lease was active"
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
pub enum ExpectedStop {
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
    pub(crate) expected: ExpectedStop,
    pub(crate) pending_signal: Option<PendingSignal>,

    pub(crate) held_signal: Option<PendingSignal>,
    pub reason: Option<StopReason>,
    pub(crate) trap: AtTrap,

    pub(crate) retrap: Option<VirtualAddress>,
    pub(crate) debugger_stop_pending: bool,

    pub(crate) armed: Option<u64>,

    pub(crate) watch_hits: BTreeMap<WatchpointId, u64>,

    pub call: catchpoints::CallPosition,

    pub(crate) stepping_call: bool,

    pub(crate) name: Option<Arc<str>>,

    pub(crate) stack_start: Option<u64>,
}

impl TraceThread {
    pub(crate) const fn starting(expected: ExpectedStop) -> Self {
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

    pub(crate) const fn holds_siblings(&self) -> bool {
        self.trap.repairing().is_some() || self.retrap.is_some()
    }
}

#[derive(Default)]
pub struct WatchState {
    pub(crate) plan: DebugRegisterPlan,
    pub(crate) generation: u64,
    pub watchpoints: BTreeMap<WatchpointId, WatchRecord>,
}

pub struct WatchRecord {
    pub watchpoint: Watchpoint,
    pub(crate) frame: Option<FrameScopeEvidence>,

    pub(crate) observed: Option<Arc<[u8]>>,

    pub(crate) value: Option<Arc<str>>,
    pub(crate) code: Option<VirtualAddress>,

    pub(super) task: Option<stack_watches::TaskWatch>,
}

pub use crate::target::events::{PendingSignal, SignalMetadata};

#[derive(Debug)]
pub struct RawStopRecord {
    pub(crate) status: String,
    pub(crate) siginfo: std::result::Result<SignalMetadata, Errno>,
}

#[derive(Debug)]
pub enum ClassifiedStop {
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
pub struct StepStart {
    pub(crate) module: Option<LoadedModule>,
    pub(crate) source: Option<SourceLocation>,
    pub(crate) code_instance: Option<CodeInstanceId>,
    pub(crate) physical_instance: Option<CodeInstanceId>,
    pub(crate) activation: Option<Activation>,

    pub(crate) stack_pointer: Option<StackPosition>,

    pub(crate) returned_to: Option<Activation>,

    pub(crate) running_on: bool,
    pub(crate) plan_addresses: BTreeSet<VirtualAddress>,

    pub(crate) targets: BTreeSet<VirtualAddress>,

    pub(crate) standing: Option<VirtualAddress>,
    pub(crate) epilogue_traversal: Option<EpilogueTraversal>,
    pub(crate) return_traversal: Option<ReturnTraversal>,

    pub(crate) resume_guard: Option<ResumeGuard>,

    pub(crate) into_call: Option<VirtualAddress>,

    pub(crate) call_return: Option<(VirtualAddress, StackPosition)>,

    pub(crate) runtime: crate::StepRuntime,

    pub(crate) panic_guards: BTreeSet<VirtualAddress>,

    /// Where exceptions through the step's frame or its callers land.
    pub(crate) landing_pads: BTreeSet<VirtualAddress>,

    /// The landing pad with no line the step reached; it goes on from there
    /// as a step over in the pad's frame.
    pub(crate) went_on_from_pad: Option<VirtualAddress>,

    pub(crate) following: bool,

    /// How many single instructions the step has run.
    pub(crate) instructions: u32,

    pub(crate) escape: BTreeSet<VirtualAddress>,

    pub(crate) loops: Option<loops::StepLoops>,

    pub(crate) returning: Option<returns::Returning>,

    pub(crate) returned: Option<returns::Returned>,

    pub(crate) new_task: Option<new_task::NewTask>,

    pub(crate) awaiting: Option<awaits::AwaitStep>,

    pub(crate) dropped: Option<awaits::RunningFuture>,

    pub(crate) judged_by_trap: Option<VirtualAddress>,
}

impl StepStart {
    pub(crate) fn plan_sites(&self) -> BTreeSet<VirtualAddress> {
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

    pub(crate) fn owns_plan_site(&self, address: VirtualAddress) -> bool {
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

pub const fn steps_instructions(kind: StepKind) -> bool {
    matches!(kind, StepKind::Instruction | StepKind::OverInstruction)
}

#[derive(Debug, Clone, Copy)]
pub struct ResumeGuard {
    pub(crate) address: VirtualAddress,
    pub(crate) stack: StackPosition,

    pub(crate) call: bool,
}

#[derive(Debug, Clone)]
pub struct ReturnTraversal {
    pub(crate) return_address: VirtualAddress,

    pub(crate) guarded_activation: Activation,
    pub(crate) retire_return_after_repair: bool,
}

#[derive(Debug, Clone)]
pub struct EpilogueTraversal {
    pub(crate) return_address: VirtualAddress,
    pub(crate) completion_addresses: BTreeSet<VirtualAddress>,
    pub(crate) retire_return_after_repair: bool,
}

#[derive(Debug, Clone, Copy)]
pub enum Resume {
    Continue,
    Step,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepOwner {
    pub(crate) thread: Pid,

    pub(crate) task: Option<crate::TaskId>,
}

#[derive(Debug, Clone)]
pub enum ActiveKind {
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

    RuntimeEval {
        thread: Pid,
        runtime: crate::RuntimeId,
        number: u64,
    },
}

pub struct ActiveExecution {
    pub id: ExecutionId,
    pub(crate) kind: ActiveKind,
    pub(crate) scope: ResumeScope,
    pub(crate) resume_threads: BTreeSet<Pid>,
}

pub enum Edit {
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
pub struct VforkWindow {
    pub(crate) child: Pid,

    pub(crate) resumed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tracked {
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
    pub(crate) origin: InferiorOrigin,
    pub tgid: ProcessId,
    pub main_thread: Pid,
    pub(crate) loaded_module: LoadedModule,
    pub threads: BTreeMap<Pid, TraceThread>,

    pub(crate) tracked: BTreeMap<Pid, Tracked>,

    pub(crate) observer: bool,

    pub(crate) vfork_windows: BTreeMap<Pid, VforkWindow>,
    pub(crate) waiter: Option<Waiter>,
    pub run: RunPhase,
    pub(crate) next_execution: u64,

    pub(crate) unfollowed_exec: Option<String>,

    pub(crate) terminating: Option<Terminating>,

    pub(crate) raw_exit_code: Option<i32>,

    pub(crate) traps: sub_engines::ProcessTraps,
    pub(crate) steps: sub_engines::ProcessSteps,
    pub(crate) runtimes: sub_engines::ProcessRuntimes,
}

#[derive(Clone, Copy, Debug)]
pub struct Terminating {
    pub(crate) signal: Signal,
    pub(crate) delivered: bool,
}

impl Inferior {
    pub(crate) fn new(
        origin: InferiorOrigin,
        tgid: ProcessId,
        main_thread: Pid,
        loaded_module: LoadedModule,
        threads: BTreeMap<Pid, TraceThread>,
        waiter: Option<Waiter>,
        run: RunPhase,
    ) -> Self {
        Self {
            origin,
            tgid,
            main_thread,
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
    pub(crate) fn exited_leader(&self, pid: Pid, thread: &TraceThread) -> bool {
        pid == self.main_thread
            && matches!(thread.state, NativeThreadState::Exiting)
            && self.threads.len() > 1
    }

    pub(crate) fn settled(&self, pid: Pid, thread: &TraceThread) -> bool {
        matches!(thread.state, NativeThreadState::Stopped) || self.exited_leader(pid, thread)
    }

    /// Defers pending signals while repairing a trap, stepping, or resuming a single thread
    /// so signal delivery cannot hijack the step or execute a handler while a trap is lifted.
    pub(crate) fn holds_signals(&self, thread: &TraceThread, expected: &ExpectedStop) -> bool {
        thread.holds_siblings()
            || matches!(expected, ExpectedStop::UserStep { .. })
            || self.run.execution().is_some_and(|active| {
                matches!(active.kind, ActiveKind::Step { .. })
                    || matches!(active.scope, ResumeScope::Thread(_))
            })
    }

    pub(crate) fn repairing(&self) -> Option<(Pid, VirtualAddress)> {
        self.threads
            .iter()
            .find_map(|(&pid, thread)| thread.trap.repairing().map(|at| (pid, at)))
    }

    pub(crate) fn next_repair(&self) -> Option<(Pid, VirtualAddress)> {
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

    pub(crate) fn vfork_child_runs(&self) -> bool {
        self.vfork_windows.values().any(|window| window.resumed)
    }

    pub(crate) fn repair_under_way(&self) -> bool {
        self.repairing().is_some()
            || self
                .traps
                .breakpoints
                .values()
                .any(|site| site.trap == Trap::Lifted(Lift::Repair))
    }

    pub(crate) fn trap_event(&mut self, pid: Pid, event: TrapEvent) -> Result<()> {
        let thread = self.thread_mut(pid)?;
        thread.trap = thread.trap.on(event).map_err(|transition| {
            backend_error(TargetError::UnexpectedWait(format!(
                "thread {pid} at a trap: {transition}"
            )))
        })?;
        Ok(())
    }

    pub(crate) fn memory_thread(&self) -> Pid {
        let stopped = |thread: &TraceThread| matches!(thread.state, NativeThreadState::Stopped);
        if self.threads.get(&self.main_thread).is_some_and(stopped) {
            return self.main_thread;
        }

        self.threads
            .iter()
            .find_map(|(&pid, thread)| stopped(thread).then_some(pid))
            .unwrap_or(self.main_thread)
    }

    pub(crate) fn thread(&self, pid: Pid) -> Result<&TraceThread> {
        self.threads
            .get(&pid)
            .ok_or_else(|| Error::UnknownThread(pid))
    }

    pub(crate) fn thread_mut(&mut self, pid: Pid) -> Result<&mut TraceThread> {
        self.threads
            .get_mut(&pid)
            .ok_or_else(|| Error::UnknownThread(pid))
    }

    pub(crate) fn forget_thread(&mut self, pid: Pid, status: &ExitStatus) {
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

    pub(crate) fn take_pending_edits(&mut self) -> Vec<Edit> {
        self.run
            .barrier_mut()
            .map(StopBarrier::take_edits)
            .unwrap_or_default()
    }

    pub(crate) fn inherited_sites(&self) -> Vec<(VirtualAddress, crate::arch::SavedTrap)> {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InferiorOrigin {
    Launched,
    Attached,

    LaunchedByExec,
}

impl InferiorOrigin {
    pub(crate) const fn owned(self) -> bool {
        matches!(self, Self::Launched | Self::LaunchedByExec)
    }

    pub(crate) const fn seized(self) -> bool {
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
    pub(crate) fn loaded(&self, load_bias: crate::LoadBias) -> LoadedModule {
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

#[allow(
    dead_code,
    reason = "some variants are only constructed by the Linux or macOS backend"
)]
#[derive(Debug, thiserror::Error)]
pub enum TargetError {
    #[error("system tracing operation failed: {0}")]
    System(#[from] crate::target::errno::TargetErrno),

    #[error("{}", format_already_traced(*process, *tracer_pid, tracer_name.as_deref()))]
    AlreadyTraced {
        process: u64,
        tracer_pid: u32,
        tracer_name: Option<String>,
    },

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

    #[error("another tracing session is already active in this process")]
    SessionActive,

    #[error("the target's thread list did not stabilize while attaching")]
    AttachThreadsUnstable,

    #[error("unsupported clone created a different thread group {0}")]
    UnsupportedClone(u64),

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
    UnknownCoreThread(u64),

    #[error("the core dump saved no floating-point registers for thread {0}")]
    CoreFloatingRegistersUnsaved(u64),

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

fn format_already_traced(process: u64, tracer_pid: u32, tracer_name: Option<&str>) -> String {
    match tracer_name {
        Some(name) if !name.is_empty() => {
            format!("process {process} is already being debugged by {name} (pid {tracer_pid})")
        }
        _ => format!("process {process} is already being debugged by pid {tracer_pid}"),
    }
}

pub struct MessageInbox {
    pub messages: RefCell<mpsc::Receiver<ControllerMessage>>,
    pub pending: RefCell<VecDeque<ControllerMessage>>,
}

impl MessageInbox {
    pub(crate) fn drain(&self) {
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
