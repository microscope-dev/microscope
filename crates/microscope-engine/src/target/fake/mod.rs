mod agent_model;
mod darwin_mach;
mod lifecycle;
mod scripted_runtime;
mod session_model;
mod traps;

use agent_model::LoggedFiles;
pub use darwin_mach::TargetPersonality;
pub use scripted_runtime::{FlatUnwindInfo, ScriptedRuntime, scripted_runtime};
use traps::{hit_harness, site_hit};

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use crate::target::errno::TargetErrno as Errno;

use crate::debug_info::{DwarfVariableInfo, UnwindInfo};
use crate::protocol::{
    Breakpoint, BreakpointHit, BreakpointId, BreakpointSpec, DebuggerEvent, ExitStatus,
    FramePresentation, InferiorState, ResolvedBreakpointLocation, ResumeScope, StateSnapshot,
    StepKind, StopReason, Watchpoint,
};

use crate::unwind::{MemoryReader, RegisterFile};
use crate::{
    AddressRange, CodeInstanceId, CodeInstanceKind, ExceptionDisposition, ImageAddress,
    LaunchOptions, PresentedFrame, SourceLocation, UnwindTermination, VirtualAddress,
    WatchpointOptions, WatchpointSpec,
};

use std::cell::RefCell;
use tokio::sync::{broadcast, oneshot, watch};

use crate::arch::Registers;
use crate::arch::x86_64::GENERAL_REGISTER_COUNT;
use crate::backend::{ControllerChannels, ControllerMessage, FileIdentity};
use crate::control::breakpoints;
use crate::control::classify::{WatchStatus, classify_stop_evidence};
use crate::control::memory::{MemoryAccessError, read_logical_memory_with};
use crate::control::run_phase::{RunPhase, StopBarrier};
use crate::control::session::{Session, Shutdown, Startup};
use crate::control::trap::{AtTrap, Lift, Trap};
use crate::control::{
    ActiveExecution, ActiveKind, BREAKPOINT_OPCODE, BreakpointOwner, BreakpointSite,
    ClassifiedStop, Controller, Edit, ExpectedStop, Inferior, InferiorOrigin, NativeThreadState,
    RawStopRecord, SessionLease, StepOwner, StepStart, TargetError, TraceThread, Tracked,
    backend_error, debug_registers, debug_thread_id, exception_info, process_id,
};
use crate::debug_info::DebugInfo;
use crate::inspect::PublicStop;
use crate::inspect::activation::StackView;
use crate::inspect::allocate_stop_id;
use crate::protocol::{ExecutionId, ProcessId, Reply, Request, StopId, WatchAccess};
use crate::target::events::{
    PendingSignal, SignalMetadata, SyscallInfo, TRAP_HARDWARE_BREAKPOINT, WaitEvent,
};
use crate::target::signals::Signal;
use crate::target::traits::{
    AgentFiles, ControlOps, ModuleMapping, ProcessDiscovery, ProcessMappings, RuntimeEnvOps,
    TargetRead, Waiter, WaiterDriver, is_vanished_tracee,
};
use crate::{Error, LoadedModule, ModuleImage, Result, ThreadId as DebugThreadId, ThreadId as Pid};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread;
use tokio::sync::mpsc;

fn answer<T>(receiver: &mut oneshot::Receiver<Result<T>>) -> String {
    match receiver.try_recv() {
        Ok(Ok(_)) => "ok".to_owned(),
        Ok(Err(error)) => format!("{error:?}"),
        Err(oneshot::error::TryRecvError::Empty) => "pending".to_owned(),
        Err(oneshot::error::TryRecvError::Closed) => "dropped".to_owned(),
    }
}

type Reader = Box<dyn FnMut() -> String>;

fn reader<T: 'static>(mut receiver: oneshot::Receiver<Result<T>>) -> Reader {
    let mut answered: Option<String> = None;
    Box::new(move || {
        if let Some(said) = &answered {
            return said.clone();
        }

        let said = answer(&mut receiver);
        if said != "pending" {
            answered = Some(said.clone());
        }
        said
    })
}

fn send(harness: &mut WatchHarness, request: Request) -> bool {
    harness
        .controller
        .handle_message(ControllerMessage::Request(request))
}

#[test]
fn a_failed_memory_read_is_no_short_read() {
    let result = read_logical_memory_with(VirtualAddress::new(0x1000), 8, &BTreeMap::new(), |_| {
        Err(MemoryAccessError::Fatal(Error::RequestCancelled))
    });
    assert!(matches!(result, Err(Error::RequestCancelled)));
}

struct UnusedUnwindInfo;

impl UnwindInfo for UnusedUnwindInfo {
    fn cfa(
        &self,
        _address: ImageAddress,
        _registers: &RegisterFile,
        _memory: &mut dyn MemoryReader,
    ) -> std::result::Result<VirtualAddress, UnwindTermination> {
        panic!("unexpected cfa lookup")
    }

    fn unwind(
        &self,
        _address: ImageAddress,
        _registers: &RegisterFile,
        _memory: &mut dyn MemoryReader,
    ) -> std::result::Result<crate::unwind::UnwindStep, UnwindTermination> {
        panic!("unexpected unwind")
    }
}

fn sectionless_elf() -> Arc<[u8]> {
    let mut header = vec![0x7f, b'E', b'L', b'F', 2, 1, 1];
    header.resize(16, 0);

    for (value, width) in [
        (3_u64, 2),
        (62, 2),
        (1, 4),
        (0, 8),
        (0, 8),
        (0, 8),
        (0, 4),
        (64, 2),
        (56, 2),
        (0, 2),
        (64, 2),
        (0, 2),
        (0, 2),
    ] {
        header.extend_from_slice(&value.to_le_bytes()[..width]);
    }

    header.into()
}

#[test]
fn outstanding_debugger_stop_is_reused_across_barriers() {
    let mut harness = watch_harness(1);
    let pid = harness.threads[0];
    let thread = harness.thread(pid);
    thread.state = NativeThreadState::Running;
    thread.debugger_stop_pending = true;

    crate::control::run_control::request_stops(&mut harness.controller)
        .expect("reuse outstanding debugger stop");

    assert!(
        harness.trace().take_actions().is_empty(),
        "an outstanding SIGSTOP must not be duplicated"
    );
    let thread = harness.thread(pid);
    assert_eq!(thread.state, NativeThreadState::StopRequested);
    assert!(thread.debugger_stop_pending);
}

#[test]
fn an_exec_stop_does_not_turn_an_outstanding_debugger_stop_into_a_signal() {
    let mut harness = watch_harness(1);
    let pid = harness.threads[0];
    harness.start_continue();
    crate::control::run_control::request_stops(&mut harness.controller).expect("request a stop");
    *harness.trace().clone.borrow_mut() = Some((pid, pid));

    harness
        .event(pid, crate::target::events::EVENT_EXEC)
        .expect("exec overtook the requested SIGSTOP");
    harness.published();
    harness.trace().set_siginfo(
        pid,
        crate::target::events::SI_TKILL,
        Some(i32::try_from(std::process::id()).expect("tracer pid fits")),
    );
    harness
        .controller
        .process_wait(WaitEvent::Stopped(pid, Signal::LINUX_SIGSTOP))
        .expect("consume the outstanding SIGSTOP");

    assert_eq!(harness.stopped(), None, "the debugger's signal is internal");
}

#[test]
fn user_breakpoint_supersedes_a_coincident_exception_barrier() {
    let mut harness = watch_harness(3);
    let [pid, breakpoint_thread, pending_thread] = harness.threads[..] else {
        unreachable!("three threads");
    };

    let exception = exception_info(crate::TargetOs::Linux, Signal::LINUX_SIGURG);
    harness.thread(pid).reason = Some(StopReason::Exception(exception.clone()));
    harness.thread(breakpoint_thread).state = NativeThreadState::Running;
    let pending = harness.thread(pending_thread);
    pending.state = NativeThreadState::StopRequested;
    pending.debugger_stop_pending = true;
    harness.inferior().run = RunPhase::gathering(
        None,
        StopBarrier::visible(pid, StopReason::Exception(exception)),
    );
    let breakpoint = StopReason::Breakpoint {
        address: Some(VirtualAddress::new(0x20)),
        hits: Arc::from([BreakpointHit {
            breakpoint: BreakpointId::new(1),
            hit_count: 1,
        }]),
    };

    crate::control::run_control::begin_visible_stop(
        &mut harness.controller,
        breakpoint_thread,
        breakpoint.clone(),
    )
    .expect("record coincident breakpoint");

    let barrier = harness
        .inferior()
        .run
        .barrier()
        .expect("pending thread keeps barrier active");
    assert_eq!(barrier.triggering_thread(), breakpoint_thread);
    assert_eq!(barrier.reason(), Some(&breakpoint));
    assert!(harness.trace().take_actions().is_empty());
}

fn virtual_step_image_for(target: crate::TargetDescription) -> Arc<ModuleImage> {
    let range = (0x10, 0x20);
    let instances = [
        (0, None, None, (0, 0x100)),
        (1, Some(0), Some(10), range),
        (2, Some(1), Some(20), range),
    ];
    let source = |line: u32| SourceLocation {
        file: crate::SourceFileId::new(0),
        line: crate::LineNumber::new(u64::from(line)).expect("nonzero line"),
        column: None,
    };

    Arc::new(ModuleImage::new(
        PathBuf::from("/test/inline"),
        target,
        AddressRange {
            start: ImageAddress::new(0),
            end: ImageAddress::new(0x100),
        },
        crate::model::ModuleMetadata {
            functions: ["physical", "middle", "leaf"]
                .into_iter()
                .enumerate()
                .map(|(id, name)| crate::FunctionInfo {
                    id: crate::FunctionId::new(u32::try_from(id).expect("small count")),
                    name: name.into(),
                    linkage_name: None,
                    declaration: None,
                    language: crate::SourceLanguage::C,
                    role: crate::CodeRole::Ordinary,
                    enclosing: None,
                    coroutine: None,
                    generics: std::sync::Arc::from([]),
                    main_subprogram: false,
                })
                .collect(),
            code_instances: instances
                .iter()
                .map(
                    |&(id, parent, call_line, (start, end))| crate::CodeInstanceInfo {
                        id: CodeInstanceId::new(id),
                        function: crate::FunctionId::new(id),
                        parent: parent.map(CodeInstanceId::new),
                        kind: call_line.map_or(CodeInstanceKind::OutOfLine, |line| {
                            CodeInstanceKind::Inline {
                                call_site: Some(source(line)),
                            }
                        }),
                        ranges: Arc::from([AddressRange {
                            start: ImageAddress::new(start),
                            end: ImageAddress::new(end),
                        }]),
                        breakpoint_entry: None,
                    },
                )
                .collect(),
            files: {
                let mut files = crate::image::lines::Files::default();
                files.intern(PathBuf::from("/test/inline.c"));
                files
            },
            lines: crate::image::lines::LineTables::default(),
            ..crate::model::ModuleMetadata::default()
        },
    ))
}

#[expect(
    clippy::too_many_lines,
    reason = "table-driven matrix testing every signal and trap stop-classification branch"
)]
#[test]
fn stop_classifier_preserves_signal_and_trap_provenance() {
    let metadata = |code| {
        Ok(SignalMetadata {
            code,
            sender: (code <= 0).then_some(71),
            fault_address: None,
        })
    };

    let classify_trap = |signal, siginfo, steps: bool, breakpoint, program_trap| {
        classify_stop_evidence(
            signal,
            "raw-status".to_owned(),
            siginfo,
            steps,
            false,
            false,
            breakpoint,
            false,
            program_trap,
            WatchStatus::Absent,
        )
    };

    let classify = |signal, siginfo, steps: bool, breakpoint| {
        classify_trap(signal, siginfo, steps, breakpoint, None)
    };

    let stepping = true;
    let running = false;
    let traced = |stop| matches!(stop, ClassifiedStop::Trace { ref watch } if watch.is_empty());

    assert!(traced(classify(
        Signal::SIGTRAP,
        metadata(crate::target::events::TRAP_TRACE),
        stepping,
        None
    )));

    assert!(traced(classify(
        Signal::SIGTRAP,
        metadata(crate::target::events::TRAP_BRKPT),
        stepping,
        None
    )));
    assert!(matches!(
        classify(
            Signal::SIGTRAP,
            metadata(crate::target::events::SI_TKILL),
            running,
            None
        ),
        ClassifiedStop::SignalDelivery(PendingSignal {
            signal: Signal::SIGTRAP,
            sender: Some(71),
            ..
        })
    ));
    assert!(matches!(
        classify(
            Signal::SIGSEGV,
            metadata(crate::target::events::SI_KERNEL),
            running,
            None
        ),
        ClassifiedStop::SignalDelivery(PendingSignal {
            signal: Signal::SIGSEGV,
            code: crate::target::events::SI_KERNEL,
            ..
        })
    ));
    assert!(matches!(
        classify(Signal::LINUX_SIGSTOP, Err(Errno::EINVAL), running, None),
        ClassifiedStop::GroupStop(Signal::LINUX_SIGSTOP)
    ));
    assert!(matches!(
        classify(Signal::SIGTRAP, Err(Errno::EIO), running, None),
        ClassifiedStop::Unclassifiable(RawStopRecord {
            siginfo: Err(Errno::EIO),
            ..
        })
    ));
    assert!(matches!(
        classify(
            Signal::SIGTRAP,
            metadata(crate::target::events::SI_KERNEL),
            running,
            Some(VirtualAddress::new(0x1234)),
        ),
        ClassifiedStop::Breakpoint(address) if address == VirtualAddress::new(0x1234)
    ));

    assert!(matches!(
        classify_trap(
            Signal::SIGTRAP,
            metadata(crate::target::events::SI_KERNEL),
            running,
            None,
            Some(VirtualAddress::new(0x1233)),
        ),
        ClassifiedStop::ProgramTrap(address) if address == VirtualAddress::new(0x1233)
    ));
    assert!(matches!(
        classify(
            Signal::SIGTRAP,
            metadata(crate::target::events::SI_KERNEL),
            running,
            None
        ),
        ClassifiedStop::Unclassifiable(_)
    ));

    for siginfo in [Err(Errno::ESRCH), metadata(EXIT_EVENT)] {
        assert!(matches!(
            classify(Signal::SIGTRAP, siginfo, stepping, None),
            ClassifiedStop::Superseded
        ));
    }
}

fn step_execution(thread: Pid, kind: StepKind, start: StepStart) -> ActiveKind {
    ActiveKind::Step {
        owner: StepOwner { thread, task: None },
        kind,
        requested: kind,
        start: Box::new(start),
        progress_owed: false,
    }
}

const EXIT_EVENT: i32 =
    crate::target::signals::Signal::SIGTRAP.number() | (crate::target::events::EVENT_EXIT << 8);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Seize(Pid),
    Interrupt(Pid),
    Detach { pid: Pid, signal: Option<Signal> },
    Kill { pid: ProcessId, signal: Signal },
    WriteWord { pid: Pid, address: u64, value: u64 },
    Continue { pid: Pid, signal: Option<Signal> },
    ContinueShutdown(Pid),
    Step(Pid),
    ContinueToSyscall(Pid),
    SetPc { pid: Pid, pc: u64 },
    SetOptions(Pid),
    RequestStop(Pid),
    ReadDebugReg { pid: Pid, index: usize },
    WriteDebugReg { pid: Pid, index: usize, value: u64 },
    InstallSite(VirtualAddress),
    RemoveSite(VirtualAddress),
    ReinstallSite(VirtualAddress),
    Spawn,
    LoadModules(Vec<(PathBuf, crate::ModuleImageId)>),
}

impl Action {
    pub(crate) const fn cont(pid: Pid) -> Self {
        Self::Continue { pid, signal: None }
    }

    pub(crate) const fn cont_sig(pid: Pid, signal: Signal) -> Self {
        Self::Continue {
            pid,
            signal: Some(signal),
        }
    }

    pub(crate) const fn detach(pid: Pid, signal: Option<Signal>) -> Self {
        Self::Detach { pid, signal }
    }

    pub(crate) const fn set_pc(pid: Pid, pc: u64) -> Self {
        Self::SetPc { pid, pc }
    }

    pub(crate) const fn write_word(pid: Pid, address: u64, value: u64) -> Self {
        Self::WriteWord {
            pid,
            address,
            value,
        }
    }

    pub(crate) const fn read_dr(pid: Pid, index: usize) -> Self {
        Self::ReadDebugReg { pid, index }
    }

    pub(crate) const fn write_dr(pid: Pid, index: usize, value: u64) -> Self {
        Self::WriteDebugReg { pid, index, value }
    }
    pub(crate) fn verb(&self) -> &'static str {
        match self {
            Self::Seize(_) => "seize",
            Self::Interrupt(_) => "interrupt",
            Self::Detach { .. } => "detach",
            Self::Kill { .. } => "kill",
            Self::WriteWord { .. } => "write_word",
            Self::Continue { .. } | Self::ContinueShutdown(_) => "continue",
            Self::Step(_) => "step",
            Self::ContinueToSyscall(_) => "continue_to_syscall",
            Self::SetPc { .. } => "set_registers",
            Self::SetOptions(_) => "set_options",
            Self::RequestStop(_) => "request_stop",
            Self::ReadDebugReg { .. } => "read",
            Self::WriteDebugReg { .. } => "write",
            Self::InstallSite(_) => "install_site",
            Self::RemoveSite(_) => "remove_site",
            Self::ReinstallSite(_) => "reinstall_site",
            Self::Spawn => "spawn",
            Self::LoadModules(_) => "load_modules",
        }
    }

    pub(crate) fn pid(&self) -> Option<Pid> {
        match *self {
            Self::Seize(pid)
            | Self::Interrupt(pid)
            | Self::Detach { pid, .. }
            | Self::WriteWord { pid, .. }
            | Self::Continue { pid, .. }
            | Self::ContinueShutdown(pid)
            | Self::Step(pid)
            | Self::ContinueToSyscall(pid)
            | Self::SetPc { pid, .. }
            | Self::SetOptions(pid)
            | Self::RequestStop(pid)
            | Self::ReadDebugReg { pid, .. }
            | Self::WriteDebugReg { pid, .. } => Some(pid),
            Self::Kill { .. }
            | Self::InstallSite(_)
            | Self::RemoveSite(_)
            | Self::ReinstallSite(_)
            | Self::Spawn
            | Self::LoadModules(_) => None,
        }
    }

    pub(crate) fn format_for(&self, os: crate::TargetOs) -> String {
        let fmt_sig = |sig: Option<Signal>| {
            sig.map_or_else(
                || "None".to_owned(),
                |s| format!("Some({})", s.name_for(os)),
            )
        };
        match self {
            Self::Seize(pid) => format!("seize {pid}"),
            Self::Interrupt(pid) => format!("interrupt {pid}"),
            Self::Detach { pid, signal } => format!("detach {pid} {}", fmt_sig(*signal)),
            Self::Kill { pid, signal } => format!("kill {} {}", pid.get(), signal.name_for(os)),
            Self::WriteWord {
                pid,
                address,
                value,
            } => format!("write_word {pid} {address:#x} {value:#x}"),
            Self::Continue { pid, signal } => format!("continue {pid} {}", fmt_sig(*signal)),
            Self::ContinueShutdown(pid) => format!("continue {pid} to shut down"),
            Self::Step(pid) => format!("step {pid}"),
            Self::ContinueToSyscall(pid) => format!("continue_to_syscall {pid}"),
            Self::SetPc { pid, pc } => format!("set_registers {pid} rip={pc:#x}"),
            Self::SetOptions(pid) => format!("set_options {pid}"),
            Self::RequestStop(pid) => format!("request_stop {pid}"),
            Self::ReadDebugReg { pid, index } => format!("read {pid} dr{index}"),
            Self::WriteDebugReg { pid, index, value } => {
                format!("write {pid} dr{index}={value:#x}")
            }
            Self::InstallSite(addr) => format!("install_site {addr}"),
            Self::RemoveSite(addr) => format!("remove_site {addr}"),
            Self::ReinstallSite(addr) => format!("reinstall_site {addr}"),
            Self::Spawn => "spawn".to_owned(),
            Self::LoadModules(mods) => {
                let names = mods
                    .iter()
                    .map(|(path, id)| format!("{}#{}", path.display(), id.get()))
                    .collect::<Vec<_>>();
                format!("load_modules {}", names.join(" "))
            }
        }
    }
}

#[derive(Default)]
pub struct FakeTrace {
    pub(crate) personality: TargetPersonality,
    actions: RefCell<Vec<Action>>,
    pub(crate) memory_write_failure: RefCell<Option<u32>>,
    registers: RefCell<BTreeMap<Pid, [u64; 8]>>,

    failures: RefCell<BTreeMap<(Pid, usize), (u32, Errno)>>,

    refusals: RefCell<BTreeMap<(Pid, usize), Errno>>,

    discard_writes: bool,
    siginfo: RefCell<BTreeMap<Pid, SignalMetadata>>,
    program_counters: RefCell<BTreeMap<Pid, u64>>,

    queued_traps: RefCell<BTreeSet<Pid>>,

    queued_stops: RefCell<BTreeSet<Pid>>,
    queue_error: Option<Pid>,

    dead: RefCell<BTreeSet<Pid>>,

    vanished: RefCell<BTreeSet<Pid>>,

    kill_point: RefCell<Option<(Pid, &'static str, u32)>>,

    fail_point: RefCell<Option<(&'static str, u32, Errno)>>,

    killed: RefCell<BTreeSet<Pid>>,

    clone: RefCell<Option<(Pid, Pid)>>,

    listed_threads: RefCell<Vec<Pid>>,

    unseizable: RefCell<BTreeSet<Pid>>,

    traced_children: RefCell<Vec<Pid>>,

    memory: RefCell<BTreeMap<u64, u64>>,

    pub(crate) stack_pointers: RefCell<BTreeMap<Pid, u64>>,

    unreadable: RefCell<BTreeSet<u64>>,

    read_failure: RefCell<Option<Errno>>,

    libraries: RefCell<BTreeMap<PathBuf, (crate::LoadBias, bool)>>,

    library_symbols: RefCell<BTreeMap<PathBuf, Vec<crate::SymbolInfo>>>,

    unreaped: RefCell<BTreeMap<Pid, WaitEvent>>,

    pub(crate) loopback: RefCell<Option<Vec<std::net::SocketAddr>>>,

    pub(crate) occupied_ports: RefCell<BTreeSet<u16>>,

    pub(super) agent_log: Arc<std::sync::Mutex<Vec<String>>>,
}

impl FakeTrace {
    fn record(&self, action: Action) {
        self.actions.borrow_mut().push(action);
    }

    pub(crate) fn set_pc(&self, pid: Pid, pc: u64) {
        self.program_counters.borrow_mut().insert(pid, pc);
    }

    pub(crate) fn took(&self, prefix: &str) -> bool {
        let os = self.target().os;
        self.take_actions()
            .iter()
            .any(|action| action.verb() == prefix || action.format_for(os).starts_with(prefix))
    }

    pub(crate) fn take_action_strings(&self) -> Vec<String> {
        let os = self.target().os;
        self.take_actions()
            .into_iter()
            .map(|action| action.format_for(os))
            .collect()
    }

    fn set_siginfo(&self, pid: Pid, code: i32, sender: Option<i32>) {
        self.siginfo.borrow_mut().insert(
            pid,
            SignalMetadata {
                code,
                sender,
                fault_address: None,
            },
        );
    }

    fn sigkill(&self, pid: Pid) {
        self.killed.borrow_mut().insert(pid);
        self.vanished.borrow_mut().insert(pid);
        self.siginfo.borrow_mut().insert(
            pid,
            SignalMetadata {
                code: EXIT_EVENT,
                sender: None,
                fault_address: None,
            },
        );
    }

    fn put_byte(&self, address: VirtualAddress, byte: u8) {
        self.put_trap_bytes(address, &[byte]);
    }

    fn put_trap_bytes(&self, address: VirtualAddress, bytes: &[u8]) {
        let mut memory = self.memory.borrow_mut();
        let base = address.get() & !7;
        let offset = usize::try_from(address.get() - base).unwrap_or(0);
        let word = memory.entry(base).or_default();
        let mut raw = word.to_ne_bytes();
        if let Some(slice) = raw.get_mut(offset..offset + bytes.len()) {
            slice.copy_from_slice(bytes);
        }
        *word = u64::from_ne_bytes(raw);
    }

    pub(crate) fn set_trap_pc(&self, pid: Pid, trap_address: u64) {
        let pc = match self.personality {
            TargetPersonality::LinuxPtrace => trap_address + 1,
            TargetPersonality::DarwinMach => trap_address,
        };
        self.set_pc(pid, pc);
    }

    fn fail_at(&self, request: &'static str) -> Result<()> {
        let mut failing = self.fail_point.borrow_mut();
        if let Some((name, remaining, error)) = failing.as_mut()
            && *name == request
        {
            if *remaining == 0 {
                let error = *error;
                *failing = None;
                return Err(backend_error(TargetError::System(error)));
            }
            *remaining -= 1;
        }
        Ok(())
    }

    fn reach(&self, pid: Pid, request: &'static str) -> Result<()> {
        self.fail_at(request)?;

        let mut point = self.kill_point.borrow_mut();
        if let Some((target, name, remaining)) = point.as_mut()
            && *target == pid
            && *name == request
        {
            if *remaining == 0 {
                *point = None;
                self.sigkill(pid);
            } else {
                *remaining -= 1;
            }
        }

        if self.killed.borrow().contains(&pid) {
            return Err(backend_error(TargetError::System(Errno::ESRCH)));
        }

        Ok(())
    }

    pub(crate) fn take_actions(&self) -> Vec<Action> {
        std::mem::take(&mut *self.actions.borrow_mut())
    }

    fn registers_of(&self, pid: Pid) -> [u64; 8] {
        self.registers.borrow().get(&pid).copied().unwrap_or([
            0,
            0,
            0,
            0,
            0,
            0,
            debug_registers::STATUS_IDLE,
            0,
        ])
    }

    fn refuse(&self, pid: Pid, register: usize, error: Errno) {
        self.refusals.borrow_mut().insert((pid, register), error);
    }

    fn fail_after(&self, pid: Pid, register: usize, skips: u32, error: Errno) {
        self.failures
            .borrow_mut()
            .insert((pid, register), (skips, error));
    }
}

impl TargetRead for FakeTrace {
    fn target(&self) -> crate::TargetDescription {
        self.personality.target_description()
    }

    fn target_thread_id(
        &self,
        _process: ProcessId,
        thread: Pid,
    ) -> Option<crate::runtime_model::TargetThreadId> {
        crate::runtime_model::TargetThreadId::new(thread.get())
    }

    fn read_word(&self, pid: Pid, address: u64) -> Result<u64> {
        self.reach(pid, "read_word")?;

        if self.unreadable.borrow().contains(&address) {
            return Err(backend_error(TargetError::System(Errno::EIO)));
        }

        Ok(self.memory.borrow().get(&address).copied().unwrap_or(0))
    }

    fn read_memory_word(
        &self,
        pid: Pid,
        address: u64,
    ) -> std::result::Result<u64, MemoryAccessError> {
        let failure = if self.reach(pid, "read_memory_word").is_err()
            || self.vanished.borrow().contains(&pid)
        {
            Some(Errno::ESRCH)
        } else {
            *self.read_failure.borrow()
        };

        if let Some(errno) = failure {
            return Err(MemoryAccessError::Fatal(backend_error(
                TargetError::System(errno),
            )));
        }

        self.read_word(pid, address)
            .map_err(|_| MemoryAccessError::Inaccessible)
    }

    fn registers(&self, pid: Pid) -> Result<Registers> {
        self.reach(pid, "registers")?;
        let pc = VirtualAddress::new(
            self.program_counters
                .borrow()
                .get(&pid)
                .copied()
                .unwrap_or(0x5000),
        );
        let sp = self.stack_pointers.borrow().get(&pid).copied().unwrap_or(0);
        let mut registers = match self.personality {
            TargetPersonality::LinuxPtrace => {
                Registers::from_general_registers([0; GENERAL_REGISTER_COUNT])
            }
            TargetPersonality::DarwinMach => Registers::Aarch64(crate::arch::aarch64::Registers {
                x: [0; 29],
                fp: 0,
                lr: 0,
                sp,
                pc: pc.get(),
                cpsr: 0,
                tpidrro: 0,
            }),
        };
        registers.set_program_counter(pc);
        registers.set_stack_pointer(sp);
        Ok(registers)
    }
}

impl ControlOps for FakeTrace {
    fn seize(&self, _process: ProcessId, pid: Pid, _exit_kill: bool) -> Result<bool> {
        self.record(Action::Seize(pid));
        Ok(!self.unseizable.borrow().contains(&pid))
    }

    fn interrupt(&self, pid: Pid) -> Result<bool> {
        self.record(Action::Interrupt(pid));
        Ok(!self.dead.borrow().contains(&pid))
    }

    fn detach(&self, pid: Pid, signal: Option<Signal>) -> Result<bool> {
        self.record(Action::Detach { pid, signal });

        Ok(self.reach(pid, "detach").is_ok())
    }

    fn kill(&self, pid: ProcessId, signal: Signal) -> Result<()> {
        self.fail_at("kill")?;
        self.record(Action::Kill { pid, signal });
        Ok(())
    }

    fn reap(&self, _pid: ProcessId) -> Result<()> {
        panic!("unexpected reap")
    }

    fn wait_status(&self, _pid: Pid) -> std::result::Result<WaitEvent, Errno> {
        panic!("unexpected wait")
    }

    fn poll_status(&self, pid: Pid) -> Option<WaitEvent> {
        self.unreaped.borrow_mut().remove(&pid)
    }

    fn write_word(&self, pid: Pid, address: u64, value: u64) -> Result<()> {
        self.record(Action::WriteWord {
            pid,
            address,
            value,
        });

        if let Some(remaining) = self.memory_write_failure.borrow_mut().as_mut() {
            if *remaining == 0 {
                return Err(backend_error(TargetError::System(Errno::EIO)));
            }
            *remaining -= 1;
        }
        Ok(())
    }

    fn continue_execution(&self, pid: Pid, signal: Option<Signal>) -> Result<()> {
        self.record(Action::Continue { pid, signal });

        if self.vanished.borrow().contains(&pid) {
            return Err(backend_error(TargetError::System(Errno::ESRCH)));
        }

        if self.queued_traps.borrow_mut().remove(&pid) {
            self.unreaped
                .borrow_mut()
                .insert(pid, WaitEvent::Stopped(pid, Signal::SIGTRAP));
        } else if self.queued_stops.borrow_mut().remove(&pid) {
            self.set_siginfo(pid, crate::target::events::SI_TKILL, None);
            self.unreaped.borrow_mut().insert(
                pid,
                WaitEvent::Stopped(pid, Signal::sigstop(self.target().os)),
            );
        }

        Ok(())
    }

    fn continue_during_shutdown(&self, pid: Pid) -> Result<()> {
        self.record(Action::ContinueShutdown(pid));
        Ok(())
    }

    fn step(&self, pid: Pid, _signal: Option<Signal>) -> Result<()> {
        self.record(Action::Step(pid));
        Ok(())
    }

    fn continue_to_syscall(&self, pid: Pid, _signal: Option<Signal>) -> Result<()> {
        self.record(Action::ContinueToSyscall(pid));
        Ok(())
    }

    fn syscall_info(&self, _pid: Pid) -> std::result::Result<SyscallInfo, Errno> {
        Err(Errno::EIO)
    }

    fn set_registers(&self, pid: Pid, registers: Registers) -> Result<()> {
        self.record(Action::SetPc {
            pid,
            pc: registers.program_counter().get(),
        });
        self.reach(pid, "set_registers")
    }

    fn set_options(&self, pid: Pid, _exit_kill: bool) -> Result<()> {
        self.record(Action::SetOptions(pid));
        self.reach(pid, "set_options")?;

        if self.vanished.borrow().contains(&pid) {
            return Err(backend_error(TargetError::System(Errno::ESRCH)));
        }

        Ok(())
    }

    fn event_message(&self, pid: Pid) -> Result<i64> {
        if self.reach(pid, "event_message").is_err() {
            return Ok(i64::from(crate::target::signals::Signal::SIGKILL.number()));
        }

        Ok(i64::try_from(self.clone.borrow().expect("a clone is pending").0.get()).unwrap_or(0))
    }

    fn signal_metadata(&self, pid: Pid) -> std::result::Result<SignalMetadata, Errno> {
        self.siginfo
            .borrow()
            .get(&pid)
            .copied()
            .ok_or(Errno::EINVAL)
    }

    fn request_stop(&self, _process: ProcessId, thread: Pid) -> Result<()> {
        self.record(Action::RequestStop(thread));

        if self.vanished.borrow().contains(&thread) {
            return Err(backend_error(TargetError::System(Errno::ESRCH)));
        }

        Ok(())
    }

    fn queued_signal(&self, pid: Pid, signal: Signal) -> Result<bool> {
        if self.queue_error == Some(pid) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "malformed signal masks",
            )
            .into());
        }
        let queued = if signal == Signal::SIGTRAP {
            &self.queued_traps
        } else if signal == Signal::sigstop(self.target().os) {
            &self.queued_stops
        } else {
            return Ok(false);
        };
        Ok(queued.borrow().contains(&pid))
    }

    fn executable(&self, _pid: Pid, _address: VirtualAddress) -> Result<bool> {
        Ok(true)
    }

    fn read_debug_register(&self, pid: Pid, index: usize) -> std::result::Result<u64, Errno> {
        self.record(Action::ReadDebugReg { pid, index });

        if self.reach(pid, "read_debug_register").is_err() {
            return Err(Errno::ESRCH);
        }

        Ok(self.registers_of(pid)[index])
    }

    fn write_debug_register(
        &self,
        pid: Pid,
        index: usize,
        value: u64,
    ) -> std::result::Result<(), Errno> {
        self.record(Action::WriteDebugReg { pid, index, value });

        if let Some(&error) = self.refusals.borrow().get(&(pid, index)) {
            return Err(error);
        }

        let mut failures = self.failures.borrow_mut();
        if let Some((skips, error)) = failures.get_mut(&(pid, index)) {
            if *skips == 0 {
                let error = *error;
                failures.remove(&(pid, index));
                return Err(error);
            }
            *skips -= 1;
        }

        drop(failures);
        if !self.discard_writes {
            let mut registers = self.registers_of(pid);
            registers[index] = value;
            self.registers.borrow_mut().insert(pid, registers);
        }

        Ok(())
    }

    fn install_breakpoint(
        &self,
        pid: Pid,
        sites: &mut BTreeMap<VirtualAddress, BreakpointSite>,
        address: VirtualAddress,
        owner: BreakpointOwner,
    ) -> Result<()> {
        self.reach(pid, "install_breakpoint")?;

        if let Some(site) = sites.get_mut(&address) {
            site.owners.insert(owner);
            return Ok(());
        }

        self.record(Action::InstallSite(address));
        let trap = crate::arch::SavedTrap::trap_for(self.target().architecture);
        self.put_trap_bytes(address, trap.as_slice());
        sites.insert(
            address,
            BreakpointSite {
                saved: self.personality.nop_trap(),
                trap: Trap::Installed,
                owners: BTreeSet::from([owner]),
            },
        );
        Ok(())
    }

    fn lift_breakpoint(
        &self,
        pid: Pid,
        sites: &mut BTreeMap<VirtualAddress, BreakpointSite>,
        address: VirtualAddress,
        lift: Lift,
    ) -> Result<()> {
        self.reach(pid, "lift_breakpoint")?;
        self.record(Action::RemoveSite(address));
        self.put_trap_bytes(address, self.personality.nop_trap().as_slice());
        sites.get_mut(&address).expect("known site").trap = Trap::Lifted(lift);
        Ok(())
    }

    fn reinstall_breakpoint(
        &self,
        pid: Pid,
        sites: &mut BTreeMap<VirtualAddress, BreakpointSite>,
        address: VirtualAddress,
    ) -> Result<()> {
        self.reach(pid, "reinstall_breakpoint")?;
        self.record(Action::ReinstallSite(address));
        let trap = crate::arch::SavedTrap::trap_for(self.target().architecture);
        self.put_trap_bytes(address, trap.as_slice());
        sites.get_mut(&address).expect("known site").trap = Trap::Installed;
        Ok(())
    }

    fn remove_breakpoint(
        &self,
        pid: Pid,
        sites: &mut BTreeMap<VirtualAddress, BreakpointSite>,
        address: VirtualAddress,
    ) -> Result<BreakpointSite> {
        self.reach(pid, "remove_breakpoint")?;
        self.record(Action::RemoveSite(address));
        self.put_trap_bytes(address, self.personality.nop_trap().as_slice());
        Ok(sites.remove(&address).expect("known site"))
    }
}

impl ProcessDiscovery for FakeTrace {
    fn spawn(&self, _executable: &Path, _options: LaunchOptions) -> Result<ProcessId> {
        self.record(Action::Spawn);
        Ok(ProcessId::new(7000))
    }

    fn spawn_waiter(
        &self,
        _process: ProcessId,
        _messages: mpsc::Sender<ControllerMessage>,
    ) -> Result<Waiter> {
        Ok(Waiter::external())
    }

    fn traced_children(&self, _process: ProcessId, _thread: Pid) -> Vec<Pid> {
        self.traced_children.borrow().clone()
    }

    fn process_threads(&self, _process: ProcessId) -> Result<Vec<Pid>> {
        Ok(self.listed_threads.borrow().clone())
    }

    fn process_start_time(&self, _process: ProcessId) -> Option<u64> {
        None
    }

    fn tracer_process(&self) -> i32 {
        i32::try_from(std::process::id()).expect("pid fits")
    }

    fn allocate_stop_id(&self) -> Result<StopId> {
        allocate_stop_id()
    }

    fn identify_module(&self, mapping: &ModuleMapping) -> Option<(PathBuf, crate::LoadBias)> {
        let libraries = self.libraries.borrow();
        let (bias, _) = libraries.get(&mapping.path)?;
        Some((mapping.path.clone(), *bias))
    }

    fn module_mappings(&self, _pid: Pid) -> Result<ProcessMappings> {
        Ok(ProcessMappings {
            files: self
                .libraries
                .borrow()
                .iter()
                .enumerate()
                .map(|(index, (path, (bias, _)))| ModuleMapping {
                    path: path.clone(),
                    inode: 100 + index as u64,
                    start: bias.get(),
                    file_offset: 0,
                    deleted: false,
                    executable: true,
                })
                .collect(),
            headers: Vec::new(),
            vdso: None,
            anonymous_code: Vec::new(),
            file_code: BTreeMap::new(),
        })
    }

    fn load_modules(
        &self,
        modules: &[(PathBuf, crate::ModuleImageId)],
        _search: &crate::debug_info::DebugFileSearch,
    ) -> Vec<Result<DebugInfo>> {
        self.record(Action::LoadModules(modules.to_vec()));
        modules
            .iter()
            .map(|(path, id)| {
                let loads = self
                    .libraries
                    .borrow()
                    .get(path)
                    .is_some_and(|(_, loads)| *loads);
                if !loads {
                    return Err(backend_error(TargetError::System(Errno::Other(8))));
                }

                let tables = crate::model::seal(
                    self.target(),
                    AddressRange {
                        start: ImageAddress::new(0),
                        end: ImageAddress::new(0x1000),
                    },
                    crate::model::ModuleMetadata {
                        symbols: self
                            .library_symbols
                            .borrow()
                            .get(path)
                            .cloned()
                            .unwrap_or_default(),
                        ..crate::model::ModuleMetadata::default()
                    },
                )
                .unwrap();
                let binding = crate::model::Binding {
                    path: Arc::new(path.clone()),
                    debug_path: None,
                    id: *id,
                };

                let image = Arc::new(ModuleImage::bind(&binding, Arc::new(tables)).unwrap());
                Ok(DebugInfo {
                    variables: Arc::new(DwarfVariableInfo::new(&image)),
                    image,
                    unwind: Arc::new(UnusedUnwindInfo),
                })
            })
            .collect()
    }

    fn thread_group_id(&self, pid: Pid) -> Result<ProcessId> {
        Ok(ProcessId::new(
            self.clone.borrow().map_or(pid, |(_, tgid)| tgid).get(),
        ))
    }

    fn load_bias(
        &self,
        _pid: ProcessId,
        _executable: &Path,
        _image_base: u64,
        _identity: FileIdentity,
    ) -> Result<crate::LoadBias> {
        Ok(crate::LoadBias::default())
    }
}

impl RuntimeEnvOps for FakeTrace {
    fn agent_files(
        &self,
        pid: ProcessId,
        _library: &[u8],
    ) -> std::result::Result<Box<dyn AgentFiles>, Arc<str>> {
        let files = LoggedFiles::new(Arc::clone(&self.agent_log));
        files.log(format!("create files in {}", pid.get()));
        Ok(Box::new(files))
    }

    fn loopback_listeners(
        &self,
        _pid: ProcessId,
    ) -> std::result::Result<Vec<std::net::SocketAddr>, Arc<str>> {
        self.loopback
            .borrow()
            .clone()
            .ok_or_else(|| "this target has no sockets".into())
    }

    fn loopback_port_occupied_by_other(&self, _pid: ProcessId, port: u16) -> bool {
        self.occupied_ports.borrow().contains(&port)
    }
}

pub struct WatchHarness {
    pub(crate) controller: Controller<FakeTrace>,
    events: broadcast::Receiver<DebuggerEvent>,
    pub(crate) threads: Vec<Pid>,
}

impl WatchHarness {
    pub(crate) fn trace(&self) -> &FakeTrace {
        &self.controller.ptrace
    }

    fn inferior(&mut self) -> &mut Inferior {
        self.controller.session.inferior_mut().expect("inferior")
    }

    fn attached(&mut self) {
        self.inferior().origin = InferiorOrigin::Attached;
    }

    pub(crate) fn stop_id(&self) -> StopId {
        self.controller
            .session
            .inferior()
            .and_then(|inferior| inferior.run.stop())
            .expect("a public stop")
            .id
    }

    fn event(&mut self, pid: Pid, event: i32) -> Result<()> {
        self.controller
            .process_wait(WaitEvent::PtraceEvent(pid, Signal::SIGTRAP, event))
    }

    pub(crate) fn add_breakpoint(&mut self, address: u64) -> Breakpoint {
        self.edit(|reply| Edit::AddBreakpoint {
            spec: BreakpointSpec::Address(VirtualAddress::new(address)),
            options: Box::default(),
            reply,
        })
        .try_recv()
        .expect("reply")
        .expect("added")
    }

    pub(crate) fn stopped(&mut self) -> Option<(DebugThreadId, StopReason)> {
        self.published().into_iter().find_map(|event| match event {
            DebuggerEvent::InferiorStopped {
                thread_id, reason, ..
            } => Some((thread_id, reason)),
            _ => None,
        })
    }

    fn add(&mut self, address: u64, byte_size: u64) -> Result<Watchpoint> {
        self.add_watching(address, byte_size, WatchAccess::Write)
    }

    fn add_watching(
        &mut self,
        address: u64,
        byte_size: u64,
        access: WatchAccess,
    ) -> Result<Watchpoint> {
        self.add_watching_with(address, byte_size, access, WatchpointOptions::default())
    }

    fn add_watching_with(
        &mut self,
        address: u64,
        byte_size: u64,
        access: WatchAccess,
        options: WatchpointOptions,
    ) -> Result<Watchpoint> {
        crate::control::watchpoints::add_watchpoint(
            &mut self.controller,
            WatchpointSpec::Location {
                address: VirtualAddress::new(address),
                byte_size,
            },
            access,
            options,
        )
    }

    pub(crate) fn store(&self, address: u64, value: u64) {
        self.trace().memory.borrow_mut().insert(address, value);
    }

    fn thread(&mut self, pid: Pid) -> &mut TraceThread {
        self.controller
            .session
            .inferior_mut()
            .and_then(|inferior| inferior.threads.get_mut(&pid))
            .expect("harness thread exists")
    }

    pub(crate) fn subscribe_events(&self) -> broadcast::Receiver<DebuggerEvent> {
        self.events.resubscribe()
    }

    fn watch_events(&mut self) -> usize {
        std::iter::from_fn(|| self.events.try_recv().ok())
            .filter(|event| matches!(event, DebuggerEvent::WatchpointsChanged { .. }))
            .count()
    }

    pub(crate) fn start_continue(&mut self) {
        let inferior = self.controller.session.inferior_mut().expect("inferior");
        inferior.run = RunPhase::running(ActiveExecution {
            id: ExecutionId::new(2),
            kind: ActiveKind::Continue,
            scope: ResumeScope::Process(process_id(inferior.tgid)),
            resume_threads: inferior.threads.keys().copied().collect(),
        });

        for thread in inferior.threads.values_mut() {
            thread.state = NativeThreadState::Running;
            thread.reason = None;
        }
    }

    pub(crate) fn settle_requested_stops(&mut self) {
        let requested = self
            .controller
            .session
            .inferior()
            .expect("inferior")
            .threads
            .iter()
            .filter(|(_, thread)| {
                thread.debugger_stop_pending
                    && matches!(thread.state, NativeThreadState::StopRequested)
            })
            .map(|(&pid, _)| pid)
            .collect::<Vec<_>>();

        for pid in requested {
            self.trace().siginfo.borrow_mut().insert(
                pid,
                SignalMetadata {
                    code: crate::target::events::SI_TKILL,
                    sender: Some(i32::try_from(std::process::id()).expect("pid fits")),
                    fault_address: None,
                },
            );
            let sigstop = Signal::sigstop(self.trace().target().os);
            self.controller
                .process_wait(WaitEvent::Stopped(pid, sigstop))
                .expect("debugger stop");
        }
    }

    pub(crate) fn trap(&mut self, pid: Pid, code: i32, status: u64) -> Result<()> {
        let mut registers = self.trace().registers_of(pid);
        registers[debug_registers::STATUS_REGISTER] = status;
        self.trace().registers.borrow_mut().insert(pid, registers);
        self.trace().siginfo.borrow_mut().insert(
            pid,
            SignalMetadata {
                code,
                sender: None,
                fault_address: None,
            },
        );
        self.controller
            .process_wait(WaitEvent::Stopped(pid, Signal::SIGTRAP))
    }

    fn watch_trap(&mut self, pid: Pid, slots: u64) -> Result<()> {
        self.trap(
            pid,
            TRAP_HARDWARE_BREAKPOINT,
            debug_registers::STATUS_IDLE | slots,
        )
    }

    pub(crate) fn hit_at(&mut self, pid: Pid, address: u64) -> Result<()> {
        self.trace().set_trap_pc(pid, address);
        self.trap(
            pid,
            crate::target::events::SI_KERNEL,
            debug_registers::STATUS_IDLE,
        )
    }

    pub(crate) fn edit<T>(
        &mut self,
        make: impl FnOnce(Reply<T>) -> Edit,
    ) -> tokio::sync::oneshot::Receiver<Result<T>> {
        let (reply, result) = tokio::sync::oneshot::channel();
        crate::control::internal_stops::edit(&mut self.controller, make(reply));
        result
    }

    pub(crate) fn published(&mut self) -> Vec<DebuggerEvent> {
        std::iter::from_fn(|| self.events.try_recv().ok())
            .filter(|event| !matches!(event, DebuggerEvent::StateChanged { .. }))
            .collect()
    }

    fn public_reason(&self) -> Option<StopReason> {
        self.controller
            .session
            .inferior()
            .and_then(|inferior| inferior.run.stop())
            .map(|stop| stop.reason.clone())
    }
}

pub fn watch_harness(thread_count: i32) -> WatchHarness {
    watch_harness_with(thread_count, TargetPersonality::LinuxPtrace)
}

pub fn watch_harness_with(thread_count: i32, personality: TargetPersonality) -> WatchHarness {
    let image = virtual_step_image_for(personality.target_description());
    let threads = (0..thread_count)
        .map(|offset| Pid::new(u64::try_from(5000 + offset).unwrap_or(5000)))
        .collect::<Vec<_>>();
    let (sender, receiver) = mpsc::channel(8);
    let (events, event_receiver) = broadcast::channel(256);
    let executable = crate::backend::ExecutableSource {
        display_path: Arc::new(PathBuf::from("/test/watch")),
        launch_path: Arc::new(PathBuf::from("/test/watch")),
        data: personality.sectionless_executable(),
        identity: FileIdentity { inode: 0 },
        process_start_time: None,
        debug_files: crate::debug_info::DebugFileSearch::default(),
    }
    .described();
    let trace = FakeTrace {
        personality,
        ..FakeTrace::default()
    };
    let mut controller = Controller::new(
        SessionLease::detached(),
        executable,
        DebugInfo {
            variables: Arc::new(DwarfVariableInfo::new(&image)),
            image: Arc::clone(&image),
            unwind: Arc::new(UnusedUnwindInfo),
        },
        ControllerChannels {
            sender,
            receiver,
            events: events.into(),
        },
        watch::Sender::new(Arc::clone(&image)),
        trace,
    );
    let pid = threads[0];
    let stopped = || TraceThread {
        state: NativeThreadState::Stopped,
        armed: Some(0),
        ..TraceThread::starting(ExpectedStop::None)
    };

    let mut inferior = Inferior {
        next_execution: 1,
        ..Inferior::new(
            InferiorOrigin::Launched,
            ProcessId::new(pid.get()),
            pid,
            LoadedModule::main(image.id(), crate::LoadBias::default()),
            threads.iter().map(|&pid| (pid, stopped())).collect(),
            None,
            RunPhase::stopped(PublicStop::new(
                StopId::new(1),
                pid,
                StopReason::Pause,
                BTreeMap::from([(
                    pid,
                    FramePresentation {
                        instruction: VirtualAddress::new(0x10),
                        frame: PresentedFrame::Physical,
                        hidden_inline_frames: 2,
                    },
                )]),
            )),
        )
    };

    inferior.thread_mut(pid).expect("first thread").reason = Some(StopReason::Pause);
    controller.session = Session::live(inferior);
    WatchHarness {
        controller,
        events: event_receiver,
        threads,
    }
}

const HIT_SITE: u64 = 0x40;

impl WatchHarness {
    fn hit(&mut self, pid: Pid) -> Result<()> {
        self.trace().set_pc(pid, HIT_SITE + 1);
        self.trap(
            pid,
            crate::target::events::SI_KERNEL,
            debug_registers::STATUS_IDLE,
        )
    }

    pub(crate) fn finish_step(&mut self, pid: Pid) -> Result<()> {
        self.trap(
            pid,
            crate::target::events::TRAP_TRACE,
            debug_registers::STATUS_IDLE,
        )
    }

    fn hit_count(&self) -> u64 {
        self.controller.traps.breakpoints[0].hit_count
    }

    fn published_stops(&mut self) -> usize {
        std::iter::from_fn(|| self.events.try_recv().ok())
            .filter(|event| matches!(event, DebuggerEvent::InferiorStopped { .. }))
            .count()
    }

    pub(crate) fn resume(&mut self) -> Result<ExecutionId> {
        let inferior = self.controller.session.inferior().expect("inferior");
        let process = process_id(inferior.tgid);
        let stop = inferior.run.stop().expect("public stop").id;
        crate::control::run_control::begin_execution(
            &mut self.controller,
            process,
            stop,
            ResumeScope::Process(process),
            ActiveKind::Continue,
            ExceptionDisposition::Pass,
        )
    }
}
