mod agent_model;
mod lifecycle;
mod session_model;
mod traps;

pub(super) use traps::{FlatUnwindInfo, ScriptedRuntime, scripted_runtime};
use traps::{hit_harness, site_hit};

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use nix::errno::Errno;
use nix::libc;

use crate::debug_info::{UnwindInfo, VariableContext, VariableInfo, VariableRuntime};
use crate::inspection::InspectionBudget;
use crate::protocol::{
    Breakpoint, BreakpointHit, BreakpointId, BreakpointSpec, DebuggerEvent, ExitStatus,
    FramePresentation, InferiorState, ResolvedBreakpointLocation, ResumeScope, StateSnapshot,
    StepKind, StopReason, Watchpoint,
};

use crate::unwind::{MemoryReader, RegisterFile};
use crate::{
    AddressRange, CodeInstanceId, CodeInstanceKind, ExceptionDisposition, ImageAddress,
    LaunchOptions, Path, PresentedFrame, SourceLocation, UnwindTermination, VariableQuery,
    VirtualAddress, WatchpointHit, WatchpointOptions, WatchpointSpec,
};

use std::cell::RefCell;
use tokio::sync::{broadcast, oneshot, watch};

use super::activation::StackView;
use super::classify::{WatchStatus, classify_stop_evidence};
use super::memory::{MemoryAccessError, read_logical_memory_with};
use super::modules::{ModuleMapping, parse_maps};
use super::native::{
    InspectionOps, ProcessDiscovery, PtraceOps, RuntimeEnvOps, interrupt_outcome,
    is_vanished_tracee, queued_in_status,
};
use super::session::Startup;
use super::trap::{AtTrap, Lift, Trap};

use super::arch::GENERAL_REGISTER_COUNT;
use super::*;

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
fn maps_parser_preserves_distinct_loads_and_rejects_corruption() {
    let maps = concat!(
        "1000-2000 r--p 00000000 00:01 7 /opt/lib/libsame.so\n",
        "2000-3000 r-xp 00001000 00:01 7 /opt/lib/libsame.so\n",
        "5000-6000 r-xp 00001000 00:01 7 /opt/lib/libsame.so\n",
        "7000-8000 r-xp 00000000 00:01 8 /opt/bin/app (deleted)\n",
        "9000-a000 r-xp 00000000 00:01 9     /opt/my libs/libspace.so\n",
        "8000-9000 r-xp 00000000 00:00 0 [vdso]\n",
        "b000-c000 rw-p 00000000 00:00 0\n",
    );
    let mapping = |path: &str, inode, start, file_offset, deleted, executable| ModuleMapping {
        path: PathBuf::from(path),
        inode,
        start,
        file_offset,
        deleted,
        executable,
    };

    assert_eq!(
        parse_maps(maps).expect("valid maps"),
        vec![
            mapping("/opt/bin/app", 8, 0x7000, 0, true, true),
            mapping("/opt/lib/libsame.so", 7, 0x1000, 0, false, false),
            mapping("/opt/lib/libsame.so", 7, 0x2000, 0x1000, false, true),
            mapping("/opt/lib/libsame.so", 7, 0x5000, 0x1000, false, true),
            mapping("/opt/my libs/libspace.so", 9, 0x9000, 0, false, true),
        ]
    );
    assert!(parse_maps("not-a-mapping").is_err());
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

struct UnusedVariableInfo;

impl VariableInfo for UnusedVariableInfo {
    fn inspect(
        &self,
        _address: ImageAddress,
        _selected: Option<crate::CodeInstanceId>,
        _query: &VariableQuery,
        _context: VariableContext,
        _runtime: &mut dyn VariableRuntime,
        _budget: &mut InspectionBudget,
    ) -> Result<Vec<crate::Variable>> {
        panic!("unexpected variable lookup")
    }

    fn visible_object(
        &self,
        _address: ImageAddress,
        _selected: Option<crate::CodeInstanceId>,
        _name: &str,
    ) -> Result<crate::debug_info::ObjectKey> {
        panic!("unexpected variable lookup")
    }

    fn captured_future(
        &self,
        _address: ImageAddress,
        _selected: Option<crate::CodeInstanceId>,
        _runtime: &mut dyn crate::debug_info::VariableRuntime,
        _budget: &mut InspectionBudget,
    ) -> Option<crate::VirtualAddress> {
        panic!("unexpected variable lookup")
    }

    fn global_object(&self, _id: crate::GlobalVariableId) -> Result<crate::debug_info::ObjectKey> {
        panic!("unexpected global variable lookup")
    }

    fn object_type(
        &self,
        _object: crate::debug_info::ObjectKey,
    ) -> std::result::Result<crate::TypeId, Arc<str>> {
        panic!("unexpected object type lookup")
    }

    fn plan_step(
        &self,
        _from: crate::TypeId,
        _step: crate::debug_info::Step<'_>,
    ) -> Result<crate::debug_info::PlannedStep> {
        panic!("unexpected step planning")
    }

    fn locate(
        &self,
        _object: crate::debug_info::ObjectKey,
        _address: Option<ImageAddress>,
        _runtime: &mut dyn VariableRuntime,
        _budget: &mut InspectionBudget,
    ) -> Result<crate::debug_info::Accessed> {
        panic!("unexpected location")
    }

    fn apply(
        &self,
        _from: &crate::debug_info::Located,
        _step: &crate::debug_info::PlannedStep,
        _indices: &[i128],
        _address: Option<ImageAddress>,
        _runtime: &mut dyn VariableRuntime,
        _budget: &mut InspectionBudget,
    ) -> Result<crate::debug_info::Accessed> {
        panic!("unexpected step")
    }

    fn load(
        &self,
        _at: &crate::debug_info::Located,
        _context: VariableContext,
        _runtime: &mut dyn VariableRuntime,
        _budget: &mut InspectionBudget,
    ) -> Result<std::result::Result<crate::VariableValue, crate::VariableState>> {
        panic!("unexpected load")
    }

    fn materialize(
        &self,
        _at: &crate::debug_info::Located,
        _context: VariableContext,
        _runtime: &mut dyn VariableRuntime,
        _budget: &mut InspectionBudget,
    ) -> Result<crate::InspectedValue> {
        panic!("unexpected materialization")
    }

    fn object_storage(
        &self,
        _object: crate::debug_info::ObjectKey,
    ) -> crate::debug_info::ObjectStorage {
        panic!("unexpected storage lookup")
    }

    fn inspect_global(
        &self,
        _id: crate::GlobalVariableId,
        _address: Option<ImageAddress>,
        _context: VariableContext,
        _runtime: &mut dyn VariableRuntime,
        _budget: &mut InspectionBudget,
    ) -> Result<crate::Variable> {
        panic!("unexpected global variable lookup")
    }

    fn dereference(
        &self,
        _reference: &crate::DereferenceReference,
        _runtime: &mut dyn VariableRuntime,
        _budget: &mut InspectionBudget,
    ) -> Result<crate::DereferencedValue> {
        panic!("unexpected dereference")
    }

    fn value_children(
        &self,
        _reference: &crate::ValueChildrenReference,
        _offset: u64,
        _limit: u32,
        _runtime: &mut dyn VariableRuntime,
        _budget: &mut InspectionBudget,
    ) -> Result<crate::ValueChildPage> {
        panic!("unexpected value child lookup")
    }

    fn call_site(
        &self,
        _return_address: ImageAddress,
        _runtime: &mut dyn VariableRuntime,
        _budget: &mut InspectionBudget,
    ) -> std::result::Result<
        Option<crate::debug_info::CallSite>,
        crate::debug_info::VariableRuntimeError,
    > {
        panic!("unexpected call site lookup")
    }

    fn tail_calls(
        &self,
        _from: ImageAddress,
        _to: ImageAddress,
    ) -> std::result::Result<
        crate::debug_info::TailCallChain,
        crate::debug_info::VariableRuntimeError,
    > {
        panic!("unexpected tail call lookup")
    }

    fn call_site_value(
        &self,
        _site: crate::debug_info::CallSiteId,
        _parameter: crate::debug_info::EntryParameter,
        _runtime: &mut dyn VariableRuntime,
        _budget: &mut InspectionBudget,
    ) -> std::result::Result<u64, crate::debug_info::VariableRuntimeError> {
        panic!("unexpected call site value")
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

    super::run_control::request_stops(&mut harness.controller)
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
    super::run_control::request_stops(&mut harness.controller).expect("request a stop");
    *harness.trace().clone.borrow_mut() = Some((pid, pid));

    harness
        .event(pid, libc::PTRACE_EVENT_EXEC)
        .expect("exec overtook the requested SIGSTOP");
    harness.published();
    harness.trace().set_siginfo(
        pid,
        libc::SI_TKILL,
        Some(i32::try_from(std::process::id()).expect("tracer pid fits")),
    );
    harness
        .controller
        .process_wait(WaitEvent::Stopped(pid, Signal::SIGSTOP))
        .expect("consume the outstanding SIGSTOP");

    assert_eq!(harness.stopped(), None, "the debugger's signal is internal");
}

#[test]
fn user_breakpoint_supersedes_a_coincident_exception_barrier() {
    let mut harness = watch_harness(3);
    let [pid, breakpoint_thread, pending_thread] = harness.threads[..] else {
        unreachable!("three threads");
    };

    let exception = exception_info(Signal::SIGURG);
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

    super::run_control::begin_visible_stop(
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

fn virtual_step_image() -> Arc<ModuleImage> {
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
        crate::TargetDescription {
            architecture: crate::Architecture::X86_64,
            byte_order: crate::ByteOrder::Little,
            pointer_width: crate::PointerWidth::Bits64,
        },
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

#[test]
fn queued_signals_are_read_from_the_threads_unblocked_pending_set() {
    let status = |pending: &str, blocked: &str| {
        format!(
            "Name:\tworker\nShdPnd:\t0000000000020010\nSigPnd:\t{pending}\nSigBlk:\t{blocked}\n"
        )
        .into_bytes()
    };

    let trap = |status: &[u8]| queued_in_status(status, Signal::SIGTRAP).expect("valid masks");
    assert!(trap(&status("0000000000000010", "0000000000000000")));
    assert!(trap(&status("0000000000010110", "0000000000000100")));
    assert!(
        !trap(&status("0000000000000010", "0000000000000010")),
        "a blocked trap cannot be dequeued by resuming"
    );
    assert!(
        !trap(&status("0000000000000000", "0000000000000000")),
        "a process-wide trap is not the thread's own"
    );
    assert_eq!(
        queued_in_status(b"SigPnd:\tnot-hex\n", Signal::SIGTRAP),
        None
    );
    assert_eq!(queued_in_status(b"", Signal::SIGTRAP), None);
}

#[test]
fn pending_signals_with_unreadable_blocking_masks_are_not_classified() {
    let status = b"SigPnd: 0000000000000010\nSigBlk: invalid\n";
    assert_eq!(
        queued_in_status(status, Signal::SIGTRAP),
        None,
        "a malformed blocking mask cannot prove the trap is unblocked"
    );
}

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
        metadata(libc::TRAP_TRACE),
        stepping,
        None
    )));

    assert!(traced(classify(
        Signal::SIGTRAP,
        metadata(libc::TRAP_BRKPT),
        stepping,
        None
    )));
    assert!(matches!(
        classify(Signal::SIGTRAP, metadata(libc::SI_TKILL), running, None),
        ClassifiedStop::SignalDelivery(PendingSignal {
            signal: Signal::SIGTRAP,
            sender: Some(71),
            ..
        })
    ));
    assert!(matches!(
        classify(Signal::SIGSEGV, metadata(libc::SI_KERNEL), running, None),
        ClassifiedStop::SignalDelivery(PendingSignal {
            signal: Signal::SIGSEGV,
            code: libc::SI_KERNEL,
            ..
        })
    ));
    assert!(matches!(
        classify(Signal::SIGSTOP, Err(Errno::EINVAL), running, None),
        ClassifiedStop::GroupStop(Signal::SIGSTOP)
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
            metadata(libc::SI_KERNEL),
            running,
            Some(VirtualAddress::new(0x1234)),
        ),
        ClassifiedStop::Breakpoint(address) if address == VirtualAddress::new(0x1234)
    ));

    assert!(matches!(
        classify_trap(
            Signal::SIGTRAP,
            metadata(libc::SI_KERNEL),
            running,
            None,
            Some(VirtualAddress::new(0x1233)),
        ),
        ClassifiedStop::ProgramTrap(address) if address == VirtualAddress::new(0x1233)
    ));
    assert!(matches!(
        classify(Signal::SIGTRAP, metadata(libc::SI_KERNEL), running, None),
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

const EXIT_EVENT: i32 = libc::SIGTRAP | (libc::PTRACE_EVENT_EXIT << 8);

#[derive(Default)]
pub(super) struct FakeTrace {
    actions: RefCell<Vec<String>>,
    pub(super) memory_write_failure: RefCell<Option<u32>>,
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

    pub(super) stack_pointers: RefCell<BTreeMap<Pid, u64>>,

    unreadable: RefCell<BTreeSet<u64>>,

    read_failure: RefCell<Option<Errno>>,

    libraries: RefCell<BTreeMap<PathBuf, (crate::LoadBias, bool)>>,

    library_symbols: RefCell<BTreeMap<PathBuf, Vec<crate::SymbolInfo>>>,

    unreaped: RefCell<BTreeMap<Pid, WaitEvent>>,

    pub(super) loopback: RefCell<Option<Vec<std::net::SocketAddr>>>,

    pub(super) agent_log: Arc<std::sync::Mutex<Vec<String>>>,
}

#[derive(Debug)]
pub(super) struct LoggedFiles {
    log: Arc<std::sync::Mutex<Vec<String>>>,
}

pub(super) const AGENT_LIBRARY: &str = "/tmp/agent/hook.so";

impl LoggedFiles {
    fn log(&self, entry: String) {
        self.log.lock().expect("the log").push(entry);
    }
}

impl super::agent_files::AgentFiles for LoggedFiles {
    fn library(&self) -> std::result::Result<&str, Arc<str>> {
        Ok(AGENT_LIBRARY)
    }

    fn script(&mut self, generation: u64, _source: &str) -> std::result::Result<String, Arc<str>> {
        self.log(format!("file {generation}"));
        Ok(format!("/tmp/agent/agent-{generation}.py"))
    }

    fn anchor(&mut self, thread: Pid) -> std::result::Result<(), Arc<str>> {
        self.log(format!("anchor {thread}"));
        Ok(())
    }

    fn acknowledge(&mut self, generation: u64) -> std::result::Result<(), Arc<str>> {
        self.log(format!("drop file {generation}"));
        Ok(())
    }

    fn close(&mut self) -> std::result::Result<(), Arc<str>> {
        self.log("close files".to_owned());
        Ok(())
    }

    fn close_after_target_exit(&mut self) -> std::result::Result<(), Arc<str>> {
        self.log("remove files".to_owned());
        Ok(())
    }
}

impl FakeTrace {
    fn record(&self, action: String) {
        self.actions.borrow_mut().push(action);
    }

    pub(super) fn set_pc(&self, pid: Pid, pc: u64) {
        self.program_counters.borrow_mut().insert(pid, pc);
    }

    pub(super) fn took(&self, prefix: &str) -> bool {
        self.take_actions()
            .iter()
            .any(|action| action.starts_with(prefix))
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
        let mut memory = self.memory.borrow_mut();
        let word = memory.entry(address.get()).or_default();
        *word = (*word & !0xff) | u64::from(byte);
    }

    fn fail_at(&self, request: &'static str) -> Result<()> {
        let mut failing = self.fail_point.borrow_mut();
        if let Some((name, remaining, error)) = failing.as_mut()
            && *name == request
        {
            if *remaining == 0 {
                let error = *error;
                *failing = None;
                return Err(backend_error(LinuxError::System(error)));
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
            return Err(backend_error(LinuxError::System(Errno::ESRCH)));
        }

        Ok(())
    }

    pub(super) fn take_actions(&self) -> Vec<String> {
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

impl InspectionOps for FakeTrace {
    fn target_thread_id(
        &self,
        _process: Pid,
        thread: Pid,
    ) -> Option<crate::runtime_model::TargetThreadId> {
        crate::runtime_model::TargetThreadId::new(u64::try_from(thread.as_raw()).ok()?)
    }

    fn read_word(&self, pid: Pid, address: u64) -> Result<u64> {
        self.reach(pid, "read_word")?;

        if self.unreadable.borrow().contains(&address) {
            return Err(backend_error(LinuxError::System(Errno::EIO)));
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
            return Err(MemoryAccessError::Fatal(backend_error(LinuxError::System(
                errno,
            ))));
        }

        self.read_word(pid, address)
            .map_err(|_| MemoryAccessError::Inaccessible)
    }

    fn registers(&self, pid: Pid) -> Result<Registers> {
        self.reach(pid, "registers")?;
        let mut registers = Registers::from_general_registers([0; GENERAL_REGISTER_COUNT]);
        registers.set_program_counter(VirtualAddress::new(
            self.program_counters
                .borrow()
                .get(&pid)
                .copied()
                .unwrap_or(0x5000),
        ));
        registers.set_stack_pointer(self.stack_pointers.borrow().get(&pid).copied().unwrap_or(0));
        Ok(registers)
    }
}

impl PtraceOps for FakeTrace {
    fn seize(&self, pid: Pid, _exit_kill: bool) -> Result<bool> {
        self.record(format!("seize {pid}"));
        Ok(!self.unseizable.borrow().contains(&pid))
    }

    fn interrupt(&self, pid: Pid) -> Result<bool> {
        self.record(format!("interrupt {pid}"));
        Ok(!self.dead.borrow().contains(&pid))
    }

    fn detach(&self, pid: Pid, signal: Option<Signal>) -> Result<bool> {
        self.record(format!("detach {pid} {signal:?}"));

        Ok(self.reach(pid, "detach").is_ok())
    }

    fn kill(&self, pid: Pid, signal: Signal) -> Result<()> {
        self.fail_at("kill")?;
        self.record(format!("kill {pid} {signal}"));
        Ok(())
    }

    fn reap(&self, _pid: Pid) -> Result<()> {
        panic!("unexpected reap")
    }

    fn wait_status(&self, _pid: Pid) -> std::result::Result<WaitEvent, Errno> {
        panic!("unexpected wait")
    }

    fn poll_status(&self, pid: Pid) -> Option<WaitEvent> {
        self.unreaped.borrow_mut().remove(&pid)
    }

    fn write_word(&self, pid: Pid, address: u64, value: u64) -> Result<()> {
        self.record(format!("write_word {pid} {address:#x} {value:#x}"));

        if let Some(remaining) = self.memory_write_failure.borrow_mut().as_mut() {
            if *remaining == 0 {
                return Err(backend_error(LinuxError::System(Errno::EIO)));
            }
            *remaining -= 1;
        }
        Ok(())
    }

    fn continue_execution(&self, pid: Pid, signal: Option<Signal>) -> Result<()> {
        self.record(format!("continue {pid} {signal:?}"));

        if self.vanished.borrow().contains(&pid) {
            return Err(backend_error(LinuxError::System(Errno::ESRCH)));
        }

        if self.queued_traps.borrow_mut().remove(&pid) {
            self.unreaped
                .borrow_mut()
                .insert(pid, WaitEvent::Stopped(pid, Signal::SIGTRAP));
        } else if self.queued_stops.borrow_mut().remove(&pid) {
            self.set_siginfo(pid, libc::SI_TKILL, None);
            self.unreaped
                .borrow_mut()
                .insert(pid, WaitEvent::Stopped(pid, Signal::SIGSTOP));
        }

        Ok(())
    }

    fn continue_during_shutdown(&self, pid: Pid) -> Result<()> {
        self.record(format!("continue {pid} to shut down"));
        Ok(())
    }

    fn step(&self, pid: Pid, _signal: Option<Signal>) -> Result<()> {
        self.record(format!("step {pid}"));
        Ok(())
    }

    fn continue_to_syscall(&self, pid: Pid, _signal: Option<Signal>) -> Result<()> {
        self.record(format!("continue_to_syscall {pid}"));
        Ok(())
    }

    fn syscall_info(
        &self,
        _pid: Pid,
    ) -> std::result::Result<super::syscalls::info::SyscallInfo, Errno> {
        Err(Errno::EIO)
    }

    fn set_registers(&self, pid: Pid, registers: Registers) -> Result<()> {
        self.record(format!(
            "set_registers {pid} rip={:#x}",
            registers.program_counter().get()
        ));
        self.reach(pid, "set_registers")
    }

    fn set_options(&self, pid: Pid, _exit_kill: bool) -> Result<()> {
        self.record(format!("set_options {pid}"));
        self.reach(pid, "set_options")?;

        if self.vanished.borrow().contains(&pid) {
            return Err(backend_error(LinuxError::System(Errno::ESRCH)));
        }

        Ok(())
    }

    fn event_message(&self, pid: Pid) -> Result<libc::c_long> {
        if self.reach(pid, "event_message").is_err() {
            return Ok(libc::c_long::from(libc::SIGKILL));
        }

        Ok(libc::c_long::from(
            self.clone.borrow().expect("a clone is pending").0.as_raw(),
        ))
    }

    fn signal_metadata(&self, pid: Pid) -> std::result::Result<SignalMetadata, Errno> {
        self.siginfo
            .borrow()
            .get(&pid)
            .copied()
            .ok_or(Errno::EINVAL)
    }

    fn request_stop(&self, _process: Pid, thread: Pid) -> Result<()> {
        self.record(format!("request_stop {thread}"));

        if self.vanished.borrow().contains(&thread) {
            return Err(backend_error(LinuxError::System(Errno::ESRCH)));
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
        let queued = match signal {
            Signal::SIGTRAP => &self.queued_traps,
            Signal::SIGSTOP => &self.queued_stops,
            _ => return Ok(false),
        };
        Ok(queued.borrow().contains(&pid))
    }

    fn executable(&self, _pid: Pid, _address: VirtualAddress) -> Result<bool> {
        Ok(true)
    }

    fn read_debug_register(&self, pid: Pid, index: usize) -> std::result::Result<u64, Errno> {
        self.record(format!("read {pid} dr{index}"));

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
        self.record(format!("write {pid} dr{index}={value:#x}"));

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

        self.record(format!("install_site {address}"));
        self.put_byte(address, BREAKPOINT_OPCODE);
        sites.insert(
            address,
            BreakpointSite {
                original_byte: 0x90,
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
        self.record(format!("remove_site {address}"));
        self.put_byte(address, 0x90);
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
        self.record(format!("reinstall_site {address}"));
        self.put_byte(address, BREAKPOINT_OPCODE);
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
        self.record(format!("remove_site {address}"));
        self.put_byte(address, 0x90);
        Ok(sites.remove(&address).expect("known site"))
    }
}

impl ProcessDiscovery for FakeTrace {
    fn spawn(&self, _executable: &Path, _options: LaunchOptions) -> Result<Pid> {
        self.record("spawn".to_owned());
        Ok(Pid::from_raw(7000))
    }

    fn spawn_waiter(
        &self,
        _process: Pid,
        _messages: mpsc::Sender<ControllerMessage>,
    ) -> Result<Waiter> {
        Ok(Waiter::external())
    }

    fn traced_children(&self, _process: Pid, _thread: Pid) -> Vec<Pid> {
        self.traced_children.borrow().clone()
    }

    fn process_threads(&self, _process: Pid) -> Result<Vec<Pid>> {
        Ok(self.listed_threads.borrow().clone())
    }

    fn process_start_time(&self, _process: Pid) -> Option<u64> {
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

    fn module_mappings(&self, _pid: Pid) -> Result<super::modules::ProcessMappings> {
        Ok(super::modules::ProcessMappings {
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
            file_code: Vec::new(),
        })
    }

    fn load_modules(
        &self,
        modules: &[(PathBuf, crate::ModuleImageId)],
        _search: &crate::debug_info::DebugFileSearch,
    ) -> Vec<Result<DebugInfo>> {
        let names = modules
            .iter()
            .map(|(path, id)| format!("{}#{}", path.display(), id.get()))
            .collect::<Vec<_>>();
        self.record(format!("load_modules {}", names.join(" ")));
        modules
            .iter()
            .map(|(path, id)| {
                let loads = self
                    .libraries
                    .borrow()
                    .get(path)
                    .is_some_and(|(_, loads)| *loads);
                if !loads {
                    return Err(backend_error(LinuxError::System(Errno::ENOEXEC)));
                }

                let tables = crate::model::seal(
                    crate::TargetDescription::X86_64,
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

                Ok(DebugInfo {
                    image: Arc::new(ModuleImage::bind(&binding, Arc::new(tables)).unwrap()),
                    unwind: Arc::new(UnusedUnwindInfo),
                    variables: Arc::new(UnusedVariableInfo),
                })
            })
            .collect()
    }

    fn thread_group_id(&self, pid: Pid) -> Result<Pid> {
        Ok(self.clone.borrow().map_or(pid, |(_, tgid)| tgid))
    }

    fn load_bias(
        &self,
        _pid: Pid,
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
        pid: Pid,
        _library: &[u8],
    ) -> std::result::Result<Box<dyn super::agent_files::AgentFiles>, Arc<str>> {
        let files = LoggedFiles {
            log: Arc::clone(&self.agent_log),
        };
        files.log(format!("create files in {pid}"));
        Ok(Box::new(files))
    }

    fn loopback_listeners(
        &self,
        _pid: Pid,
    ) -> std::result::Result<Vec<std::net::SocketAddr>, Arc<str>> {
        self.loopback
            .borrow()
            .clone()
            .ok_or_else(|| "this target has no sockets".into())
    }
}

pub(super) struct WatchHarness {
    pub(super) controller: Controller<FakeTrace>,
    events: broadcast::Receiver<DebuggerEvent>,
    pub(super) threads: Vec<Pid>,
}

impl WatchHarness {
    pub(super) fn trace(&self) -> &FakeTrace {
        &self.controller.ptrace
    }

    fn inferior(&mut self) -> &mut Inferior {
        self.controller.session.inferior_mut().expect("inferior")
    }

    fn attached(&mut self) {
        self.inferior().origin = InferiorOrigin::Attached;
    }

    pub(super) fn stop_id(&self) -> StopId {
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

    pub(super) fn add_breakpoint(&mut self, address: u64) -> Breakpoint {
        self.edit(|reply| Edit::AddBreakpoint {
            spec: BreakpointSpec::Address(VirtualAddress::new(address)),
            options: Box::default(),
            reply,
        })
        .try_recv()
        .expect("reply")
        .expect("added")
    }

    pub(super) fn stopped(&mut self) -> Option<(DebugThreadId, StopReason)> {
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
        super::watchpoints::add_watchpoint(
            &mut self.controller,
            WatchpointSpec::Location {
                address: VirtualAddress::new(address),
                byte_size,
            },
            access,
            options,
        )
    }

    pub(super) fn store(&self, address: u64, value: u64) {
        self.trace().memory.borrow_mut().insert(address, value);
    }

    fn thread(&mut self, pid: Pid) -> &mut TraceThread {
        self.controller
            .session
            .inferior_mut()
            .and_then(|inferior| inferior.threads.get_mut(&pid))
            .expect("harness thread exists")
    }

    fn watch_events(&mut self) -> usize {
        std::iter::from_fn(|| self.events.try_recv().ok())
            .filter(|event| matches!(event, DebuggerEvent::WatchpointsChanged { .. }))
            .count()
    }

    pub(super) fn start_continue(&mut self) {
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

    pub(super) fn settle_requested_stops(&mut self) {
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
                    code: libc::SI_TKILL,
                    sender: Some(i32::try_from(std::process::id()).expect("pid fits")),
                    fault_address: None,
                },
            );
            self.controller
                .process_wait(WaitEvent::Stopped(pid, Signal::SIGSTOP))
                .expect("debugger stop");
        }
    }

    pub(super) fn trap(&mut self, pid: Pid, code: i32, status: u64) -> Result<()> {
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

    pub(super) fn hit_at(&mut self, pid: Pid, address: u64) -> Result<()> {
        self.trace().set_pc(pid, address + 1);
        self.trap(pid, libc::SI_KERNEL, debug_registers::STATUS_IDLE)
    }

    pub(super) fn edit<T>(
        &mut self,
        make: impl FnOnce(Reply<T>) -> Edit,
    ) -> tokio::sync::oneshot::Receiver<Result<T>> {
        let (reply, result) = tokio::sync::oneshot::channel();
        super::internal_stops::edit(&mut self.controller, make(reply));
        result
    }

    pub(super) fn published(&mut self) -> Vec<DebuggerEvent> {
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

pub(super) fn watch_harness(thread_count: i32) -> WatchHarness {
    let image = virtual_step_image();
    let threads = (0..thread_count)
        .map(|offset| Pid::from_raw(5000 + offset))
        .collect::<Vec<_>>();
    let (sender, receiver) = mpsc::channel(8);
    let (events, event_receiver) = broadcast::channel(256);
    let executable = crate::backend::ExecutableSource {
        display_path: Arc::new(PathBuf::from("/test/watch")),
        launch_path: Arc::new(PathBuf::from("/test/watch")),
        data: sectionless_elf(),
        identity: FileIdentity { inode: 0 },
        process_start_time: None,
        debug_files: crate::debug_info::DebugFileSearch::default(),
    }
    .described();
    let mut controller = Controller::new(
        SessionLease::detached(),
        executable,
        DebugInfo {
            image: Arc::clone(&image),
            unwind: Arc::new(UnusedUnwindInfo),
            variables: Arc::new(UnusedVariableInfo),
        },
        ControllerChannels {
            sender,
            receiver,
            events: events.into(),
        },
        watch::Sender::new(Arc::clone(&image)),
        FakeTrace::default(),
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
        self.trap(pid, libc::SI_KERNEL, debug_registers::STATUS_IDLE)
    }

    pub(super) fn finish_step(&mut self, pid: Pid) -> Result<()> {
        self.trap(pid, libc::TRAP_TRACE, debug_registers::STATUS_IDLE)
    }

    fn hit_count(&self) -> u64 {
        self.controller.traps.breakpoints[0].hit_count
    }

    fn published_stops(&mut self) -> usize {
        std::iter::from_fn(|| self.events.try_recv().ok())
            .filter(|event| matches!(event, DebuggerEvent::InferiorStopped { .. }))
            .count()
    }

    pub(super) fn resume(&mut self) -> Result<ExecutionId> {
        let inferior = self.controller.session.inferior().expect("inferior");
        let process = process_id(inferior.tgid);
        let stop = inferior.run.stop().expect("public stop").id;
        super::run_control::begin_execution(
            &mut self.controller,
            process,
            stop,
            ResumeScope::Process(process),
            ActiveKind::Continue,
            ExceptionDisposition::Pass,
        )
    }
}
