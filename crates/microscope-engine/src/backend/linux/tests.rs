mod agent_model;
mod session_model;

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

#[test]
fn arming_programs_each_thread_disabled_first_and_verifies_it() {
    let mut harness = watch_harness(3);
    let watchpoint = harness.add(0x6006, 4).expect("arm watchpoint");
    assert_eq!(
        watchpoint.coverage.as_ref(),
        [
            AddressRange {
                start: VirtualAddress::new(0x6006),
                end: VirtualAddress::new(0x6008),
            },
            AddressRange {
                start: VirtualAddress::new(0x6008),
                end: VirtualAddress::new(0x600a),
            },
        ]
    );
    let control = 0x0055_0005;
    let expected = harness
        .threads
        .iter()
        .flat_map(|pid| {
            [
                format!("write {pid} dr7=0x0"),
                format!("write {pid} dr0=0x6006"),
                format!("write {pid} dr1=0x6008"),
                format!("write {pid} dr7={control:#x}"),
                format!("read {pid} dr7"),
                format!("read {pid} dr0"),
                format!("read {pid} dr1"),
            ]
        })
        .collect::<Vec<_>>();
    assert_eq!(harness.trace().take_actions(), expected);
    assert_eq!(harness.watch_events(), 1);

    for pid in harness.threads.clone() {
        assert_eq!(harness.thread(pid).armed, Some(1));
        assert_eq!(harness.trace().registers_of(pid)[7], control);
    }
}

#[test]
fn a_failure_on_any_thread_restores_every_thread_and_publishes_nothing() {
    for failing_thread in 0..3 {
        let mut harness = watch_harness(3);
        let first = harness.add(0x7000, 8).expect("arm first watchpoint");
        let armed = harness
            .threads
            .iter()
            .map(|&pid| harness.trace().registers_of(pid))
            .collect::<Vec<_>>();
        harness.watch_events();
        let failing = harness.threads[failing_thread];
        harness.trace().fail_after(failing, 1, 0, Errno::ENOSPC);

        let result = harness.add(0x8000, 8);
        assert!(
            matches!(
                result,
                Err(Error::WatchpointHardwareBusy { thread }) if thread == debug_thread_id(failing)
            ),
            "{result:?}"
        );

        for (index, &pid) in harness.threads.clone().iter().enumerate() {
            assert_eq!(
                harness.trace().registers_of(pid)[7],
                armed[index][7],
                "thread {index} keeps only the first watchpoint"
            );
            assert_eq!(harness.thread(pid).armed, Some(1));
        }

        assert_eq!(harness.watch_events(), 0);
        let inferior = harness.controller.session.inferior().expect("inferior");
        assert_eq!(
            inferior
                .traps
                .watch
                .watchpoints
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            [first.id]
        );
        assert_eq!(inferior.traps.watch.generation, 1);
    }
}

#[test]
fn readback_mismatches_report_unavailable_hardware_and_arm_nothing() {
    let mut harness = watch_harness(2);
    harness.controller.ptrace.discard_writes = true;
    let result = harness.add(0xa000, 8);
    assert!(
        matches!(result, Err(Error::HardwareWatchpointsUnavailable(_))),
        "{result:?}"
    );
    assert_eq!(harness.watch_events(), 0);
    assert!(
        harness
            .controller
            .session
            .inferior()
            .expect("inferior")
            .traps
            .watch
            .watchpoints
            .is_empty()
    );
}

#[test]
fn a_new_thread_that_cannot_be_armed_never_runs() {
    let mut harness = watch_harness(1);
    harness.add(0xc000, 8).expect("arm");
    harness.start_continue();
    let child = Pid::from_raw(6000);
    harness
        .inferior()
        .threads
        .insert(child, TraceThread::starting(ExpectedStop::None));
    harness.trace().fail_after(child, 0, 0, Errno::ENOSPC);
    harness.trace().take_actions();
    harness
        .controller
        .process_wait(WaitEvent::Stopped(child, Signal::SIGSTOP))
        .expect("thread start");
    harness.settle_requested_stops();

    let reason = harness.public_reason().expect("a public stop");
    assert!(
        matches!(
            &reason,
            StopReason::WatchpointArmFailed { thread_id, .. } if *thread_id == debug_thread_id(child)
        ),
        "{reason:?}"
    );
    let actions = harness.trace().take_actions();
    assert!(
        !actions
            .iter()
            .any(|action| action.starts_with(&format!("continue {child}"))),
        "{actions:?}"
    );

    harness.trace().fail_after(child, 0, 0, Errno::ENOSPC);
    let stop = harness.stop_id();
    let tgid = harness.threads[0];
    let result = super::run_control::begin_execution(
        &mut harness.controller,
        process_id(tgid),
        stop,
        ResumeScope::Process(process_id(tgid)),
        ActiveKind::Continue,
        ExceptionDisposition::Pass,
    );
    assert!(
        matches!(result, Err(Error::WatchpointHardwareBusy { thread }) if thread == debug_thread_id(child)),
        "{result:?}"
    );
    assert!(!harness.trace().took("continue"),);
}

#[test]
fn hits_are_attributed_from_dr6_without_rewinding_the_pc() {
    let mut harness = watch_harness(1);
    let pid = harness.threads[0];
    let first = harness.add(0xd000, 8).expect("first");
    let second = harness.add(0xd008, 8).expect("second");

    harness.trace().set_pc(pid, 0x41);
    harness.inferior().traps.breakpoints.insert(
        VirtualAddress::new(0x40),
        BreakpointSite {
            original_byte: 0x90,
            trap: Trap::Installed,
            owners: BTreeSet::from([BreakpointOwner::User(BreakpointId::new(1))]),
        },
    );
    harness.start_continue();
    harness.trace().take_actions();
    harness.watch_trap(pid, 0b11).expect("watch trap");

    let StopReason::Watchpoint { hits } = harness.public_reason().expect("stop") else {
        panic!("expected a watchpoint stop");
    };

    assert_eq!(
        hits.iter().map(|hit| hit.watchpoint).collect::<Vec<_>>(),
        [first.id, second.id]
    );
    let actions = harness.trace().take_actions();
    assert!(
        !actions
            .iter()
            .any(|action| action.starts_with("set_registers"))
    );
    let read = actions
        .iter()
        .position(|action| action == &format!("read {pid} dr6"))
        .expect("DR6 was read");
    assert_eq!(
        actions[read + 1],
        format!("write {pid} dr6={:#x}", debug_registers::STATUS_IDLE),
        "DR6 is cleared once consumed"
    );
}

#[test]
fn stale_status_is_never_consulted_outside_debug_exceptions() {
    let mut harness = watch_harness(1);
    let pid = harness.threads[0];
    harness.add(0xd000, 8).expect("arm");
    harness.trace().set_pc(pid, 0x41);
    harness.inferior().traps.breakpoints.insert(
        VirtualAddress::new(0x40),
        BreakpointSite {
            original_byte: 0x90,
            trap: Trap::Installed,
            owners: BTreeSet::from([BreakpointOwner::User(BreakpointId::new(1))]),
        },
    );
    harness.controller.traps.breakpoints.push(Breakpoint {
        pending_locations: Arc::from([]),
        pending_reason: None,
        id: BreakpointId::new(1),
        spec: BreakpointSpec::Address(VirtualAddress::new(0x40)),
        locations: Arc::from([]),
        hit_condition: None,
        condition: None,
        log_message: None,
        hit_count: 0,
        enabled: true,
        temporary: false,
    });
    harness.start_continue();
    harness.trace().take_actions();

    harness
        .trap(pid, libc::SI_KERNEL, debug_registers::STATUS_IDLE | 0b1)
        .expect("int3");
    assert_eq!(
        harness.public_reason(),
        Some(StopReason::Breakpoint {
            address: Some(VirtualAddress::new(0x40)),
            hits: Arc::from([BreakpointHit {
                breakpoint: BreakpointId::new(1),
                hit_count: 1,
            }]),
        })
    );
    assert!(
        !harness
            .trace()
            .take_actions()
            .iter()
            .any(|action| action.contains("dr6")),
        "DR6 is not read at an int3 stop"
    );
}

#[test]
fn a_hit_while_stepping_over_a_breakpoint_completes_the_repair_and_stops() {
    let mut harness = watch_harness(1);
    let pid = harness.threads[0];
    let watchpoint = harness.add(0xe000, 8).expect("arm");
    let site = VirtualAddress::new(0x40);
    {
        let inferior = harness.inferior();
        inferior.traps.breakpoints.insert(
            site,
            BreakpointSite {
                original_byte: 0x90,
                trap: Trap::Lifted(Lift::Repair),
                owners: BTreeSet::from([BreakpointOwner::User(BreakpointId::new(1))]),
            },
        );
    }

    harness.start_continue();
    harness.thread(pid).trap = AtTrap::Repairing { at: site };
    harness.trace().take_actions();
    harness
        .trap(
            pid,
            libc::TRAP_TRACE,
            debug_registers::STATUS_IDLE | 1 << 14 | 0b1,
        )
        .expect("watched repair step");

    let StopReason::Watchpoint { hits } = harness.public_reason().expect("stop") else {
        panic!("expected the repair step's hit");
    };

    assert_eq!(hits[0].watchpoint, watchpoint.id);
    let inferior = harness.controller.session.inferior().expect("inferior");
    assert!(!inferior.repair_under_way());
    assert_eq!(
        inferior.traps.breakpoints[&site].trap,
        Trap::Installed,
        "the site is restored"
    );
    assert_eq!(inferior.threads[&pid].trap, AtTrap::Clear);
}

#[test]
fn detaching_disarms_every_thread_first_and_never_redelivers_a_watch_trap() {
    let mut harness = watch_harness(2);
    harness.add(0xf000, 8).expect("arm");
    {
        let inferior = harness.inferior();
        inferior.origin = InferiorOrigin::Attached;
    }

    harness.start_continue();

    let (reply, result) = tokio::sync::oneshot::channel();
    super::lifecycle::begin_shutdown(&mut harness.controller, Some(reply));
    let [first, second] = harness.threads[..] else {
        unreachable!("two threads");
    };

    let mut registers = harness.trace().registers_of(first);
    registers[debug_registers::STATUS_REGISTER] = debug_registers::STATUS_IDLE | 0b1;
    harness
        .trace()
        .registers
        .borrow_mut()
        .insert(first, registers);
    harness
        .trace()
        .set_siginfo(first, TRAP_HARDWARE_BREAKPOINT, None);
    assert!(super::lifecycle::handle_detach_wait(
        &mut harness.controller,
        WaitEvent::Stopped(first, Signal::SIGTRAP)
    ));
    harness.trace().take_actions();
    assert!(!super::lifecycle::handle_detach_wait(
        &mut harness.controller,
        WaitEvent::PtraceEvent(second, Signal::SIGTRAP, libc::PTRACE_EVENT_STOP)
    ));
    result
        .blocking_recv()
        .expect("shutdown reply")
        .expect("detached");

    let actions = harness.trace().take_actions();
    let first_detach = actions
        .iter()
        .position(|action| action.starts_with("detach"))
        .expect("threads were detached");

    for pid in [first, second] {
        let disarm = actions
            .iter()
            .position(|action| action == &format!("write {pid} dr7=0x0"))
            .expect("every thread is disarmed");
        assert!(disarm < first_detach, "{actions:?}");
        assert!(
            actions.contains(&format!("detach {pid} None")),
            "no signal is delivered on detach: {actions:?}"
        );
    }
}

#[test]
fn ending_a_session_lets_through_a_waiter_blocked_on_a_full_queue() {
    let mut harness = watch_harness(2);
    harness.attached();
    let sender = harness.controller.message_sender.clone();
    let filler = WaitEvent::Exited(Pid::from_raw(9000), 0);
    while sender.try_send(ControllerMessage::Wait(filler)).is_ok() {}
    let held = WaitEvent::Exited(Pid::from_raw(9001), 0);
    let stop = Arc::new(AtomicBool::new(false));
    let handle = thread::spawn({
        let stop = Arc::clone(&stop);
        move || {
            let _ = sender.blocking_send(ControllerMessage::Wait(held));
            while !stop.load(Ordering::Acquire) {
                thread::park();
            }
        }
    });
    harness.inferior().waiter = Some(Waiter {
        thread: Some(WaiterThread { stop, handle }),
        hub: None,
    });

    let (ended, end) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let (reply, result) = tokio::sync::oneshot::channel();
        super::lifecycle::begin_shutdown(&mut harness.controller, Some(reply));
        let result = result.blocking_recv().expect("shutdown reply");
        let _ = ended.send((result, harness));
    });
    let (result, harness) = end
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the session ends while its waiter waits on a full queue");
    assert!(result.is_ok(), "{result:?}");
    harness.controller.drain_messages();
    let pending = harness.controller.inbox.pending.borrow();
    assert!(
        pending
            .iter()
            .any(|message| matches!(message, ControllerMessage::Wait(status) if *status == held)),
        "the waiter's status is kept for the controller"
    );
}

#[test]
fn detaching_a_process_killed_from_outside_succeeds() {
    let mut harness = watch_harness(2);
    harness.add_breakpoint(0x40);
    harness.attached();

    for &pid in &harness.threads {
        harness.trace().sigkill(pid);
    }

    harness.trace().take_actions();
    while harness.events.try_recv().is_ok() {}

    let (reply, result) = tokio::sync::oneshot::channel();
    super::lifecycle::begin_shutdown(&mut harness.controller, Some(reply));
    let result = result.blocking_recv().expect("shutdown reply");
    assert!(result.is_ok(), "{result:?}");
    assert!(harness.controller.session.inferior().is_none());
    let detached = std::iter::from_fn(|| harness.events.try_recv().ok())
        .filter(|event| matches!(event, DebuggerEvent::InferiorDetached { .. }))
        .count();
    assert_eq!(detached, 1, "clients learn the process is gone");
}

fn two_location_breakpoint() -> Breakpoint {
    Breakpoint {
        pending_locations: Arc::from([]),
        pending_reason: None,
        id: BreakpointId::new(1),
        spec: BreakpointSpec::Address(VirtualAddress::new(HIT_SITE)),
        locations: Arc::from([HIT_SITE, HIT_SITE + 0x10].map(|address| {
            ResolvedBreakpointLocation {
                location: crate::BreakpointLocation::Virtual(VirtualAddress::new(address)),
                code_instances: Arc::from([]),
                library: None,
            }
        })),
        hit_condition: None,
        condition: None,
        log_message: None,
        hit_count: 0,
        enabled: true,
        temporary: false,
    }
}

#[test]
fn a_breakpoint_a_dying_process_cannot_take_is_not_taken_back() {
    let mut harness = watch_harness(1);
    let pid = harness.threads[0];
    let breakpoint = two_location_breakpoint();
    *harness.trace().kill_point.borrow_mut() = Some((pid, "install_breakpoint", 1));
    let controller = &mut harness.controller;
    let inferior = controller.session.inferior_mut().expect("inferior");
    let error = breakpoints::install_logical_breakpoint(&controller.ptrace, inferior, &breakpoint)
        .expect_err("the second trap fails");
    assert!(is_vanished_tracee(&error), "{error:?}");
    assert!(
        !harness
            .trace()
            .take_actions()
            .iter()
            .any(|action| action.starts_with("remove_site")),
        "nothing is taken back"
    );
    let inferior = harness.inferior();
    let sites = inferior
        .traps
        .breakpoints
        .keys()
        .copied()
        .collect::<Vec<_>>();
    assert_eq!(sites, [VirtualAddress::new(HIT_SITE)]);
    assert_eq!(
        inferior.traps.breakpoints[&VirtualAddress::new(HIT_SITE)].trap,
        Trap::Installed
    );
    let memory = harness.trace().memory.borrow();
    assert_eq!(
        memory.get(&HIT_SITE).map(|word| word & 0xff),
        Some(u64::from(BREAKPOINT_OPCODE)),
        "the first trap is in memory, as its record says"
    );
    assert_ne!(
        memory.get(&(HIT_SITE + 0x10)).map(|word| word & 0xff),
        Some(u64::from(BREAKPOINT_OPCODE)),
        "the second trap was never written"
    );
}

#[test]
fn a_rollback_a_dying_process_cannot_take_reports_its_death() {
    for (failing, killing) in [
        ("install_breakpoint", "remove_breakpoint"),
        ("remove_breakpoint", "install_breakpoint"),
    ] {
        let mut harness = watch_harness(1);
        let pid = harness.threads[0];
        let breakpoint = two_location_breakpoint();
        let controller = &mut harness.controller;
        let inferior = controller.session.inferior_mut().expect("inferior");
        if failing == "remove_breakpoint" {
            breakpoints::install_logical_breakpoint(&controller.ptrace, inferior, &breakpoint)
                .expect("installed");
        }

        *harness.trace().fail_point.borrow_mut() = Some((failing, 1, Errno::EIO));
        *harness.trace().kill_point.borrow_mut() = Some((pid, killing, 0));
        let controller = &mut harness.controller;
        let inferior = controller.session.inferior_mut().expect("inferior");
        let error = if failing == "install_breakpoint" {
            breakpoints::install_logical_breakpoint(&controller.ptrace, inferior, &breakpoint)
        } else {
            breakpoints::remove_logical_breakpoint(&controller.ptrace, inferior, &breakpoint)
        }
        .expect_err("the second trap fails");
        assert!(
            harness.trace().kill_point.borrow().is_none(),
            "the thread was killed in the rollback of {failing}"
        );
        assert!(is_vanished_tracee(&error), "{failing}: {error:?}");
    }
}

#[test]
fn an_attached_stop_collects_traps_queued_behind_its_interrupt() {
    let mut harness = watch_harness(2);
    let watchpoint = harness.add(0x1_0000, 8).expect("arm");
    let [first, second] = harness.threads[..] else {
        unreachable!("two threads");
    };

    harness.attached();
    harness.start_continue();
    harness.trace().queued_traps.borrow_mut().insert(second);
    harness.trace().take_actions();

    harness.watch_trap(first, 1).expect("first hit");
    assert!(
        harness
            .trace()
            .take_actions()
            .contains(&format!("interrupt {second}"))
    );
    harness
        .event(second, libc::PTRACE_EVENT_STOP)
        .expect("interrupt stop");
    assert_eq!(
        harness.public_reason(),
        None,
        "the queued trap is collected first"
    );
    assert_eq!(
        harness.trace().take_actions(),
        [format!("continue {second} None")]
    );

    harness.trace().queued_traps.borrow_mut().clear();
    harness.watch_trap(second, 1).expect("queued hit");
    assert!(matches!(
        harness.public_reason(),
        Some(StopReason::Watchpoint { ref hits }) if hits[0].watchpoint == watchpoint.id
    ));
    let inferior = harness.controller.session.inferior().expect("inferior");

    for pid in [first, second] {
        assert!(matches!(
            inferior.threads[&pid].reason,
            Some(StopReason::Watchpoint { ref hits }) if hits[0].thread == debug_thread_id(pid)
        ));
    }
}

#[test]
fn shutting_down_publishes_the_exit_of_a_thread_too_far_gone_to_interrupt() {
    let mut harness = watch_harness(2);
    let [_, sibling] = harness.threads[..] else {
        unreachable!("two threads");
    };

    harness.attached();
    harness.start_continue();
    harness
        .inferior()
        .thread_mut(sibling)
        .expect("thread")
        .state = NativeThreadState::Exiting;
    harness.trace().dead.borrow_mut().insert(sibling);
    harness.trace().take_actions();
    while harness.events.try_recv().is_ok() {}

    let (reply, _result) = tokio::sync::oneshot::channel();
    super::lifecycle::begin_shutdown(&mut harness.controller, Some(reply));
    super::lifecycle::handle_detach_wait(&mut harness.controller, WaitEvent::Exited(sibling, 3));
    let published = std::iter::from_fn(|| harness.events.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        published.iter().any(|event| matches!(
            event,
            DebuggerEvent::ThreadExited { thread_id, .. } if *thread_id == debug_thread_id(sibling)
        )),
        "{published:?}"
    );
}

impl WatchHarness {
    fn begin_attach(&mut self) -> tokio::sync::oneshot::Receiver<Result<StopId>> {
        let (reply, attached) = tokio::sync::oneshot::channel();
        let traced = self.controller.session.traced_mut().expect("traced");
        traced.startup = Some(Startup::Attach { reply, rescans: 0 });
        let inferior = &mut traced.inferior;
        inferior.origin = InferiorOrigin::Attached;
        inferior.run = RunPhase::gathering(
            None,
            StopBarrier::visible(inferior.tgid, StopReason::Attach),
        );

        for thread in inferior.threads.values_mut() {
            *thread = TraceThread::starting(ExpectedStop::InitialAttach);
        }

        self.trace().listed_threads.replace(self.threads.clone());
        self.trace().take_actions();
        attached
    }

    fn interrupted(&mut self, pid: Pid) -> Result<()> {
        self.event(pid, libc::PTRACE_EVENT_STOP)
    }

    fn cloned(&mut self, parent: Pid, child: Pid) -> Result<()> {
        let tgid = self.controller.session.inferior().expect("inferior").tgid;
        self.trace().clone.replace(Some((child, tgid)));
        self.event(parent, libc::PTRACE_EVENT_CLONE)
    }
}

#[test]
fn an_attach_traces_threads_created_while_their_creators_were_seized() {
    let mut harness = watch_harness(1);
    let leader = harness.threads[0];
    let mut attached = harness.begin_attach();

    let untraced = Pid::from_raw(5100);
    harness.trace().listed_threads.borrow_mut().push(untraced);

    harness.interrupted(leader).expect("leader stops");
    assert_eq!(
        harness.trace().take_actions(),
        [format!("seize {untraced}"), format!("interrupt {untraced}")]
    );
    assert!(
        attached.try_recv().is_err(),
        "{:?}",
        harness.public_reason()
    );

    harness.interrupted(untraced).expect("new thread stops");
    attached
        .try_recv()
        .expect("attach replied")
        .expect("attached");
    assert_eq!(harness.public_reason(), Some(StopReason::Attach));
    let inferior = harness.controller.session.inferior().expect("inferior");
    assert_eq!(
        inferior.threads.keys().copied().collect::<Vec<_>>(),
        [leader, untraced]
    );
}

#[test]
fn an_attach_whose_seized_threads_die_traces_the_threads_left_before_ending() {
    let mut harness = watch_harness(2);
    let (leader, seized) = (harness.threads[0], harness.threads[1]);
    let mut attached = harness.begin_attach();

    let inferior = harness.inferior();
    inferior.threads.remove(&leader);
    inferior.tracked.insert(leader, Tracked::Unseized);
    inferior.run = RunPhase::gathering(None, StopBarrier::visible(seized, StopReason::Attach));
    let untraced = Pid::from_raw(5100);
    harness
        .trace()
        .listed_threads
        .replace(vec![leader, untraced]);

    harness
        .controller
        .process_wait(WaitEvent::Signaled(seized, Signal::SIGKILL, false))
        .expect("seized thread dies");
    assert_eq!(
        harness.trace().take_actions(),
        [format!("seize {untraced}"), format!("interrupt {untraced}")]
    );
    assert!(attached.try_recv().is_err(), "the attach still waits");
    let mut ended = false;
    while let Ok(event) = harness.events.try_recv() {
        ended |= matches!(event, DebuggerEvent::InferiorExited { .. });
    }

    assert!(!ended, "the process lives on in {untraced}");

    harness.trace().listed_threads.replace(vec![leader]);
    harness
        .controller
        .process_wait(WaitEvent::Signaled(untraced, Signal::SIGKILL, false))
        .expect("last thread dies");
    let mut ended = None;
    while let Ok(event) = harness.events.try_recv() {
        if let DebuggerEvent::InferiorExited { status, .. } = event {
            ended = Some(status);
        }
    }

    assert!(
        matches!(ended, Some(ExitStatus::Terminated(_))),
        "{ended:?}"
    );
    assert!(
        attached.try_recv().expect("attach replied").is_err(),
        "the attach fails"
    );
}

#[test]
fn an_interrupt_kept_past_a_clone_event_resumes_the_thread_unseen() {
    let mut harness = watch_harness(1);
    let leader = harness.threads[0];
    let child = Pid::from_raw(5001);
    let mut attached = harness.begin_attach();

    harness.trace().listed_threads.borrow_mut().push(child);
    harness.cloned(leader, child).expect("clone event");
    harness.interrupted(child).expect("new thread starts");
    attached
        .try_recv()
        .expect("attach replied")
        .expect("attached");
    harness.resume().expect("continue");
    harness.trace().take_actions();
    while harness.events.try_recv().is_ok() {}

    harness.interrupted(leader).expect("kept interrupt");
    assert_eq!(
        harness.trace().take_actions(),
        [format!("continue {leader} None")]
    );
    assert_eq!(harness.public_reason(), None);
    assert_eq!(harness.published_stops(), 0);
}

#[test]
fn a_fork_child_loses_each_trap_it_inherited_even_one_lifted_since() {
    let mut harness = hit_harness(1, ">=1");
    let parent = harness.threads[0];
    let child = Pid::from_raw(6000);
    harness.trace().clone.replace(Some((child, child)));
    harness
        .event(parent, libc::PTRACE_EVENT_FORK)
        .expect("fork event");
    harness.hit(parent).expect("breakpoint stop");
    assert_eq!(harness.public_reason(), Some(site_hit(1)));

    harness.resume().expect("continue");
    assert!(harness.trace().take_actions().ends_with(&[
        format!("remove_site {HIT_SITE:#x}"),
        format!("step {parent}")
    ]));

    harness.store(HIT_SITE, u64::from(BREAKPOINT_OPCODE));
    harness
        .controller
        .process_wait(WaitEvent::Stopped(child, Signal::SIGSTOP))
        .expect("child's first stop");
    assert_eq!(
        harness.trace().take_actions(),
        [
            format!("write_word {child} {HIT_SITE:#x} 0x90"),
            format!("detach {child} None"),
        ]
    );
}

#[test]
fn a_fork_child_loses_a_trap_whose_word_reaches_an_unmapped_page() {
    let mut harness = hit_harness(1, ">=1");
    let parent = harness.threads[0];
    let child = Pid::from_raw(6000);
    let site = VirtualAddress::new(0x1ffd);
    harness.inferior().traps.breakpoints.insert(
        site,
        BreakpointSite {
            original_byte: 0x55,
            trap: Trap::Installed,
            owners: BTreeSet::from([BreakpointOwner::Runtime]),
        },
    );
    harness.store(0x1ff8, 0xcc00_0000_0000);
    harness.trace().unreadable.borrow_mut().insert(site.get());

    harness.trace().clone.replace(Some((child, child)));
    harness
        .event(parent, libc::PTRACE_EVENT_FORK)
        .expect("fork event");
    harness.trace().take_actions();
    harness
        .controller
        .process_wait(WaitEvent::Stopped(child, Signal::SIGSTOP))
        .expect("child's first stop");

    let actions = harness.trace().take_actions();
    assert!(
        actions.contains(&format!("write_word {child} 0x1ff8 0x550000000000")),
        "the child loses the trap at {site}: {actions:?}"
    );
    assert!(
        actions.contains(&format!("detach {child} None")),
        "{actions:?}"
    );
}

#[test]
fn a_fork_whose_parent_is_killed_before_its_event_still_cleans_the_child() {
    let mut harness = hit_harness(1, ">=1");
    let parent = harness.threads[0];
    let child = Pid::from_raw(6000);

    super::breakpoints::remove_breakpoint_owner(
        &mut harness.controller,
        VirtualAddress::new(HIT_SITE),
        BreakpointOwner::User(BreakpointId::new(1)),
    )
    .expect("removed");
    harness.start_continue();
    harness.trace().take_actions();
    harness.trace().sigkill(parent);

    harness.store(HIT_SITE, u64::from(BREAKPOINT_OPCODE));

    for status in [
        WaitEvent::Stopped(child, Signal::SIGSTOP),
        WaitEvent::PtraceEvent(parent, Signal::SIGTRAP, libc::PTRACE_EVENT_FORK),
        WaitEvent::PtraceEvent(parent, Signal::SIGTRAP, libc::PTRACE_EVENT_EXIT),
        WaitEvent::Signaled(parent, Signal::SIGKILL, false),
    ] {
        assert!(harness.controller.handle_wait(status));
    }

    assert!(harness.controller.session.inferior().is_none());
    let actions = harness.trace().take_actions();
    assert!(
        actions.contains(&format!("write_word {child} {HIT_SITE:#x} 0x90")),
        "the child loses the trap it inherited: {actions:?}"
    );
    assert!(
        actions.contains(&format!("detach {child} None")),
        "{actions:?}"
    );
    assert!(
        !actions.iter().any(|action| action.starts_with("kill")),
        "no process is killed: {actions:?}"
    );
}

#[test]
fn a_panic_releases_an_attached_process_as_a_detach_would() {
    let mut harness = watch_harness(2);
    harness.attached();
    let (trapped, signaled) = (harness.threads[0], harness.threads[1]);
    let site = VirtualAddress::new(0x40);
    harness.inferior().traps.breakpoints.insert(
        site,
        BreakpointSite {
            original_byte: 0x55,
            trap: Trap::Installed,
            owners: BTreeSet::from([BreakpointOwner::Runtime]),
        },
    );
    harness.trace().put_byte(site, BREAKPOINT_OPCODE);
    harness.trace().set_pc(trapped, 0x41);
    harness.trace().set_siginfo(trapped, libc::SI_KERNEL, None);
    harness
        .trace()
        .unreaped
        .borrow_mut()
        .insert(trapped, WaitEvent::Stopped(trapped, Signal::SIGTRAP));
    harness
        .controller
        .inbox
        .pending
        .borrow_mut()
        .push_back(ControllerMessage::Wait(WaitEvent::Stopped(
            signaled,
            Signal::SIGUSR1,
        )));
    harness.trace().take_actions();

    super::panic_release::release_after_panic(&mut harness.controller);

    let actions = harness.trace().take_actions();

    for expected in [
        format!("write_word {trapped} 0x40 0x55"),
        format!("set_registers {trapped} rip=0x40"),
        format!("write {trapped} dr7=0x0"),
        format!("write {signaled} dr7=0x0"),
        format!("detach {trapped} None"),
        format!("detach {signaled} Some(SIGUSR1)"),
    ] {
        assert!(actions.contains(&expected), "{expected} in {actions:#?}");
    }

    assert!(harness.controller.session.inferior().is_none());
}

#[test]
fn a_vanished_attached_process_leaves_its_killed_child_to_be_reaped() {
    let mut harness = watch_harness(1);
    harness.attached();
    let child = Pid::from_raw(6000);
    let inferior = harness.inferior();
    inferior.tracked.insert(child, Tracked::Killed);
    inferior.threads.clear();
    harness.controller.shutdown = Some(Shutdown::default());
    super::lifecycle::detach_when_stopped(&mut harness.controller).expect("detach");
    assert!(harness.controller.session.inferior().is_none());
    assert_eq!(
        harness
            .controller
            .session
            .orphans_mut()
            .map(|orphans| orphans.killed.clone()),
        Some(BTreeSet::from([child]))
    );
}

#[test]
fn a_fork_event_whose_thread_is_killed_as_its_message_is_read_is_superseded() {
    let mut harness = hit_harness(1, ">=1");
    let parent = harness.threads[0];
    harness.start_continue();
    harness
        .trace()
        .set_siginfo(parent, libc::SIGTRAP | (libc::PTRACE_EVENT_FORK << 8), None);

    *harness.trace().kill_point.borrow_mut() = Some((parent, "event_message", 0));
    assert!(harness.controller.handle_wait(WaitEvent::PtraceEvent(
        parent,
        Signal::SIGTRAP,
        libc::PTRACE_EVENT_FORK,
    )));
    assert!(harness.trace().kill_point.borrow().is_none());
    let inferior = harness.controller.session.inferior().expect("inferior");
    assert!(
        !(inferior.tracked.values()).any(|record| matches!(record, Tracked::ForkChild { .. })),
        "no child is expected: {:?}",
        inferior.tracked
    );
    assert_eq!(harness.thread(parent).state, NativeThreadState::Running);
}

#[test]
fn unreadable_signal_queue_stops_attach_draining_before_resuming_any_thread() {
    let mut harness = watch_harness(2);
    harness.attached();
    harness
        .trace()
        .queued_traps
        .borrow_mut()
        .insert(harness.threads[0]);
    harness.controller.ptrace.queue_error = Some(harness.threads[1]);
    harness.trace().take_actions();
    let error = super::lifecycle::drain_queued_traps(&mut harness.controller)
        .expect_err("queue evidence is required");
    assert!(error.to_string().contains("malformed signal masks"));
    assert!(
        harness.trace().take_actions().is_empty(),
        "no thread may run on unknown queue evidence"
    );
}

#[test]
fn continuing_tolerates_threads_killed_by_a_siblings_exit() {
    let mut harness = watch_harness(3);
    let [first, second, third] = harness.threads[..] else {
        unreachable!("three threads");
    };

    harness
        .trace()
        .vanished
        .borrow_mut()
        .extend([second, third]);
    let stop = harness.stop_id();
    super::run_control::begin_execution(
        &mut harness.controller,
        process_id(first),
        stop,
        ResumeScope::Process(process_id(first)),
        ActiveKind::Continue,
        ExceptionDisposition::Pass,
    )
    .expect("the continue succeeds");
    assert_eq!(harness.thread(first).state, NativeThreadState::Running);

    for pid in [second, third] {
        assert_eq!(harness.thread(pid).state, NativeThreadState::Exiting);
    }

    for pid in [second, third, first] {
        harness
            .controller
            .process_wait(WaitEvent::Exited(pid, 0))
            .expect("exit");
    }

    assert!(harness.controller.session.inferior().is_none());
}

#[test]
fn a_seized_thread_whose_start_precedes_its_clone_event_is_armed_before_running() {
    let mut harness = watch_harness(1);
    harness.add(0x1_2000, 8).expect("arm");
    let parent = harness.threads[0];
    harness.attached();
    harness.start_continue();
    let child = Pid::from_raw(6100);
    *harness.trace().clone.borrow_mut() = Some((child, parent));
    harness.trace().take_actions();

    harness
        .event(child, libc::PTRACE_EVENT_STOP)
        .expect("early child stop is retained");
    assert!(harness.trace().take_actions().is_empty());
    harness
        .event(parent, libc::PTRACE_EVENT_CLONE)
        .expect("clone event");

    let actions = harness.trace().take_actions();
    let armed = actions
        .iter()
        .position(|action| action == &format!("write {child} dr7=0x90001"))
        .expect("the child was armed");
    let resumed = actions
        .iter()
        .position(|action| action == &format!("continue {child} None"))
        .expect("the child was resumed");
    assert!(armed < resumed, "{actions:?}");
    assert_eq!(harness.public_reason(), None, "no unclassifiable stop");
}

#[test]
fn a_new_thread_killed_out_of_its_first_stop_is_retired_by_its_exit() {
    let mut harness = watch_harness(1);
    let parent = harness.threads[0];
    harness.start_continue();
    let child = Pid::from_raw(6100);
    *harness.trace().clone.borrow_mut() = Some((child, parent));
    harness
        .event(parent, libc::PTRACE_EVENT_CLONE)
        .expect("clone event");

    harness.trace().vanished.borrow_mut().insert(child);
    harness
        .event(child, libc::PTRACE_EVENT_STOP)
        .expect("the killed child's start is no failure");
    assert_eq!(harness.thread(child).state, NativeThreadState::Exiting);

    for pid in [child, parent] {
        harness
            .controller
            .process_wait(WaitEvent::Exited(pid, 0))
            .expect("exit");
    }

    assert!(harness.controller.session.inferior().is_none());
}

#[test]
fn a_requested_stop_that_sigkill_ended_since_is_superseded() {
    let mut harness = watch_harness(2);
    let [first, second] = harness.threads[..] else {
        unreachable!("two threads");
    };

    harness.attached();
    harness.start_continue();
    super::run_control::begin_pause(&mut harness.controller, process_id(first)).expect("pause");

    harness.trace().set_siginfo(second, EXIT_EVENT, None);
    harness
        .event(second, libc::PTRACE_EVENT_STOP)
        .expect("a superseded stop is no failure");
    assert_eq!(harness.thread(second).state, NativeThreadState::Running);

    harness
        .event(first, libc::PTRACE_EVENT_STOP)
        .expect("first stop");
    assert_eq!(harness.public_reason(), None, "the second thread runs");
    harness
        .event(second, libc::PTRACE_EVENT_EXIT)
        .expect("exit event");
    harness
        .controller
        .process_wait(WaitEvent::Exited(second, 0))
        .expect("exit");
    assert_eq!(harness.public_reason(), Some(StopReason::Pause));
}

#[test]
fn a_pause_ends_once_a_thread_reaped_before_its_request_is_retired() {
    let mut harness = watch_harness(2);
    let [first, second] = harness.threads[..] else {
        unreachable!("two threads");
    };

    harness.start_continue();

    harness.trace().vanished.borrow_mut().insert(second);
    super::run_control::begin_pause(&mut harness.controller, process_id(first))
        .expect("a reaped thread does not fail the pause");
    harness.trace().vanished.borrow_mut().clear();
    harness
        .controller
        .process_wait(WaitEvent::Exited(second, 0))
        .expect("exit");
    harness.settle_requested_stops();
    assert_eq!(harness.public_reason(), Some(StopReason::Pause));
}

#[test]
fn a_stop_whose_thread_sigkill_ends_while_it_is_handled_waits_for_the_exit() {
    let mut harness = watch_harness(2);
    let [stepping, sibling] = harness.threads[..] else {
        unreachable!("two threads");
    };

    harness.start_continue();
    let inferior = harness.inferior();
    inferior.run.execution_mut().expect("execution").kind =
        step_execution(stepping, StepKind::OverInstruction, StepStart::default());
    inferior.thread_mut(stepping).expect("thread").expected = ExpectedStop::UserStep {
        kind: StepKind::OverInstruction,
    };

    *harness.trace().kill_point.borrow_mut() = Some((stepping, "registers", 0));
    harness
        .trace()
        .set_siginfo(stepping, libc::TRAP_TRACE, None);
    assert!(
        harness
            .controller
            .handle_wait(WaitEvent::Stopped(stepping, Signal::SIGTRAP))
    );
    assert!(
        harness.trace().kill_point.borrow().is_none(),
        "the handler read the killed thread's registers"
    );
    assert_eq!(harness.thread(stepping).state, NativeThreadState::Running);

    for status in [
        WaitEvent::PtraceEvent(stepping, Signal::SIGTRAP, libc::PTRACE_EVENT_EXIT),
        WaitEvent::PtraceEvent(sibling, Signal::SIGTRAP, libc::PTRACE_EVENT_EXIT),
        WaitEvent::Exited(stepping, 0),
        WaitEvent::Exited(sibling, 0),
    ] {
        assert!(harness.controller.handle_wait(status));
    }

    assert!(harness.controller.session.inferior().is_none());
}

#[test]
fn a_trap_whose_thread_sigkill_ends_while_it_is_classified_is_superseded() {
    let mut harness = watch_harness(1);
    harness.add(0x1_1000, 8).expect("arm");
    let pid = harness.threads[0];
    harness.start_continue();
    *harness.trace().kill_point.borrow_mut() = Some((pid, "read_debug_register", 0));
    harness
        .watch_trap(pid, 0b1)
        .expect("a superseded trap is no failure");
    assert!(harness.trace().kill_point.borrow().is_none());
    assert_eq!(harness.thread(pid).state, NativeThreadState::Running);
    assert_eq!(harness.public_reason(), None);
}

#[test]
fn repairs_after_the_debuggers_own_kill_are_left_undone() {
    let mut harness = watch_harness(3);
    harness.add_breakpoint(0x40);
    harness.start_continue();
    let [leader, repairing, running] = harness.threads[..] else {
        unreachable!("three threads");
    };

    let site = VirtualAddress::new(0x40);
    let inferior = harness.inferior();
    inferior
        .traps
        .breakpoints
        .get_mut(&site)
        .expect("the site")
        .trap = Trap::Lifted(Lift::Repair);
    inferior.thread_mut(repairing).expect("thread").trap = AtTrap::Repairing { at: site };
    inferior.thread_mut(running).expect("thread").trap = AtTrap::MustStepOver { at: site };

    let (reply, mut killed) = tokio::sync::oneshot::channel();
    super::lifecycle::kill(&mut harness.controller, reply);

    for pid in [leader, repairing, running] {
        harness.trace().sigkill(pid);
    }

    for status in [
        WaitEvent::PtraceEvent(leader, Signal::SIGTRAP, libc::PTRACE_EVENT_EXIT),
        WaitEvent::Signaled(repairing, Signal::SIGKILL, false),
        WaitEvent::PtraceEvent(running, Signal::SIGTRAP, libc::PTRACE_EVENT_EXIT),
        WaitEvent::Signaled(running, Signal::SIGKILL, false),
        WaitEvent::Signaled(leader, Signal::SIGKILL, false),
    ] {
        assert!(harness.controller.handle_wait(status));
    }

    assert!(harness.controller.session.inferior().is_none());
    assert!(matches!(killed.try_recv(), Ok(Ok(()))), "the kill succeeds");
    let kills = harness
        .trace()
        .take_actions()
        .into_iter()
        .filter(|action| action.starts_with("kill"))
        .count();
    assert_eq!(kills, 1, "the debugger does not give up on its own kill");
}

const HIT_SITE: u64 = 0x40;

fn hit_harness(thread_count: i32, hit_condition: &str) -> WatchHarness {
    let mut harness = watch_harness(thread_count);
    harness.controller.traps.breakpoints.push(Breakpoint {
        pending_locations: Arc::from([]),
        pending_reason: None,
        id: BreakpointId::new(1),
        spec: BreakpointSpec::Address(VirtualAddress::new(HIT_SITE)),
        locations: Arc::from([ResolvedBreakpointLocation {
            location: crate::BreakpointLocation::Virtual(VirtualAddress::new(HIT_SITE)),
            code_instances: Arc::from([]),
            library: None,
        }]),
        hit_condition: Some(hit_condition.parse().expect("test hit condition")),
        condition: None,
        log_message: None,
        hit_count: 0,
        enabled: true,
        temporary: false,
    });
    harness.controller.traps.next_breakpoint_id = 2;
    harness.inferior().traps.breakpoints.insert(
        VirtualAddress::new(HIT_SITE),
        BreakpointSite {
            original_byte: 0x90,
            trap: Trap::Installed,
            owners: BTreeSet::from([BreakpointOwner::User(BreakpointId::new(1))]),
        },
    );
    harness.store(HIT_SITE, u64::from(BREAKPOINT_OPCODE));
    harness.start_continue();
    harness.trace().take_actions();
    harness
}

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

fn site_hit(hit_count: u64) -> StopReason {
    StopReason::Breakpoint {
        address: Some(VirtualAddress::new(HIT_SITE)),
        hits: Arc::from([BreakpointHit {
            breakpoint: BreakpointId::new(1),
            hit_count,
        }]),
    }
}

#[test]
fn declined_hits_lift_the_trap_only_once_every_sibling_stopped() {
    let mut harness = hit_harness(3, "==2");
    let [first, second, third] = harness.threads[..] else {
        panic!("three threads");
    };

    harness.hit(first).expect("declined hit");
    let actions = harness.trace().take_actions();
    assert!(
        actions.contains(&format!("request_stop {second}")),
        "{actions:?}"
    );
    assert!(
        actions.contains(&format!("request_stop {third}")),
        "{actions:?}"
    );
    assert!(
        !actions
            .iter()
            .any(|action| action.starts_with("remove_site") || action.starts_with("step")),
        "the trap was lifted while siblings ran: {actions:?}"
    );

    harness.settle_requested_stops();
    let actions = harness.trace().take_actions();
    let repair = [
        format!("remove_site {HIT_SITE:#x}"),
        format!("step {first}"),
    ];
    assert!(actions.ends_with(&repair), "{actions:?}");

    harness.finish_step(first).expect("repair step");
    let actions = harness.trace().take_actions();
    let resumed = [
        format!("reinstall_site {HIT_SITE:#x}"),
        format!("continue {first} None"),
        format!("continue {second} None"),
        format!("continue {third} None"),
    ];
    assert!(actions.ends_with(&resumed), "{actions:?}");
    assert_eq!(harness.published_stops(), 0);
    assert_eq!(harness.public_reason(), None);
    assert_eq!(harness.hit_count(), 1);

    harness.hit(second).expect("stopping hit");
    harness.settle_requested_stops();
    assert_eq!(harness.public_reason(), Some(site_hit(2)));
    assert_eq!(harness.published_stops(), 1);
}

#[test]
fn a_visible_stop_during_an_internal_stop_wins_and_the_declined_hit_counts_once() {
    let mut harness = hit_harness(2, "==5");
    let [first, second] = harness.threads[..] else {
        panic!("two threads");
    };

    harness.hit(first).expect("declined hit");

    harness.trace().set_siginfo(second, 0, Some(1));
    harness
        .controller
        .process_wait(WaitEvent::Stopped(second, Signal::SIGUSR1))
        .expect("signal stop");
    assert!(matches!(
        harness.public_reason(),
        Some(StopReason::Exception(exception)) if exception.code == Signal::SIGUSR1.code()
    ));
    let declined = harness.thread(first);
    assert_eq!(declined.reason, None);
    assert_eq!(
        declined.trap,
        AtTrap::MustStepOver {
            at: VirtualAddress::new(HIT_SITE)
        }
    );
    harness.trace().take_actions();

    harness.resume().expect("resume");
    let actions = harness.trace().take_actions();
    assert!(
        actions.ends_with(&[
            format!("remove_site {HIT_SITE:#x}"),
            format!("step {first}")
        ]),
        "{actions:?}"
    );
    harness.finish_step(first).expect("repair step");
    let actions = harness.trace().take_actions();
    assert!(
        actions.ends_with(&[
            format!("reinstall_site {HIT_SITE:#x}"),
            format!("continue {first} None"),
            format!("continue {second} Some(SIGUSR1)"),
        ]),
        "{actions:?}"
    );
    assert_eq!(harness.hit_count(), 1);
}

#[test]
fn a_breakpoint_replaced_where_a_paused_repair_stands_is_stepped_over() {
    let mut harness = hit_harness(1, "==2");
    let pid = harness.threads[0];
    harness.hit(pid).expect("declined hit");
    super::run_control::begin_pause(&mut harness.controller, process_id(pid)).expect("pause");

    harness.settle_requested_stops();
    assert_eq!(harness.public_reason(), Some(StopReason::Pause));

    harness
        .edit(|reply| Edit::RemoveBreakpoint {
            id: BreakpointId::new(1),
            reply,
        })
        .try_recv()
        .expect("reply")
        .expect("removed");
    harness.add_breakpoint(HIT_SITE);
    harness.trace().take_actions();

    harness.resume().expect("resume");
    assert_eq!(
        harness.trace().take_actions(),
        [format!("remove_site {HIT_SITE:#x}"), format!("step {pid}")]
    );
}

#[test]
fn a_breakpoint_hit_where_a_signal_interrupted_a_step_is_stepped_over() {
    let mut harness = hit_harness(1, "==2");
    let pid = harness.threads[0];
    let inferior = harness.inferior();
    inferior.run.execution_mut().expect("execution").kind =
        step_execution(pid, StepKind::Instruction, StepStart::default());
    inferior.thread_mut(pid).expect("thread").expected = ExpectedStop::UserStep {
        kind: StepKind::Instruction,
    };

    harness.trace().set_pc(pid, HIT_SITE);
    let child_exited = Signal::new(libc::SIGCHLD).expect("SIGCHLD");
    deliver(&mut harness, pid, child_exited);
    assert_eq!(
        harness.trace().take_actions().last(),
        Some(&format!("continue {pid} Some({child_exited:?})"))
    );

    harness.hit(pid).expect("the trap at the guard");
    assert_eq!(harness.hit_count(), 1);
    assert_eq!(
        harness.trace().take_actions(),
        [
            format!("set_registers {pid} rip={HIT_SITE:#x}"),
            format!("remove_site {HIT_SITE:#x}"),
            format!("step {pid}"),
        ]
    );
    harness.finish_step(pid).expect("repair step");
    assert_eq!(
        harness.public_reason(),
        Some(StopReason::Step {
            kind: StepKind::Instruction
        })
    );
    assert_eq!(harness.hit_count(), 1);
}

#[test]
fn a_hit_on_a_breakpoint_removed_while_running_is_dropped() {
    let mut harness = watch_harness(2);
    let breakpoint = harness.add_breakpoint(0x40);
    harness.start_continue();
    harness.trace().take_actions();
    harness.published();

    let mut removed = harness.edit(|reply| Edit::RemoveBreakpoint {
        id: breakpoint.id,
        reply,
    });

    harness
        .hit_at(Pid::from_raw(5000), 0x40)
        .expect("breakpoint trap");
    harness.settle_requested_stops();

    let removed = removed.try_recv().expect("reply").expect("removed");
    assert_eq!((removed.id, removed.hit_count), (breakpoint.id, 1));
    let actions = harness.trace().take_actions();
    assert_eq!(
        &actions[actions.len() - 3..],
        [
            "remove_site 0x40",
            "continue 5000 None",
            "continue 5001 None"
        ],
        "the thread resumes the restored instruction without a repair: {actions:?}"
    );
    assert!(
        !harness
            .published()
            .iter()
            .any(|event| matches!(event, DebuggerEvent::InferiorStopped { .. })),
        "a removed breakpoint's hit is never published"
    );
    let inferior = harness.controller.session.inferior().expect("inferior");
    assert!(inferior.traps.breakpoints.is_empty());
    assert!(
        inferior
            .threads
            .values()
            .all(|thread| thread.trap.owed().is_none() && thread.reason.is_none())
    );
}

#[test]
fn another_thread_at_a_stepping_plans_site_is_stepped_over_while_the_others_are_stopped() {
    let mut harness = watch_harness(2);
    let (stepping, other) = (harness.threads[0], harness.threads[1]);
    harness.start_continue();
    {
        let inferior = harness.inferior();
        let active = inferior.run.execution_mut().expect("execution");
        active.kind = step_execution(
            stepping,
            StepKind::OverSource,
            StepStart {
                plan_addresses: BTreeSet::from([VirtualAddress::new(0x40)]),
                ..StepStart::default()
            },
        );
        let execution = active.id;
        let owner = BreakpointOwner::Plan(execution);
        inferior
            .traps
            .plan_sites
            .insert(execution, BTreeSet::from([VirtualAddress::new(0x40)]));
        inferior.traps.breakpoints.insert(
            VirtualAddress::new(0x40),
            BreakpointSite {
                original_byte: 0x90,
                trap: Trap::Installed,
                owners: BTreeSet::from([owner]),
            },
        );
    }

    harness.published();
    harness.trace().take_actions();

    harness.hit_at(other, 0x40).expect("plan site trap");
    assert_eq!(
        harness.trace().take_actions(),
        ["set_registers 5001 rip=0x40", "request_stop 5000"],
        "the stepping thread stops before the site is lifted"
    );
    harness.settle_requested_stops();
    assert_eq!(
        harness.trace().take_actions(),
        ["remove_site 0x40", "step 5001"]
    );
    harness
        .trap(other, libc::TRAP_TRACE, debug_registers::STATUS_IDLE)
        .expect("repair step");

    assert_eq!(
        harness.trace().take_actions(),
        [
            "reinstall_site 0x40",
            "continue 5000 None",
            "continue 5001 None"
        ]
    );
    assert!(
        !harness
            .published()
            .iter()
            .any(|event| matches!(event, DebuggerEvent::InferiorStopped { .. })),
        "the stepping plan's site is never reported for another thread"
    );
    let inferior = harness.controller.session.inferior().expect("inferior");
    assert!(inferior.run.barrier().is_none() && !inferior.repair_under_way());
    assert_eq!(
        inferior.run.execution().map(|active| active.id),
        Some(ExecutionId::new(2))
    );
}

#[test]
fn a_step_ends_at_its_site_where_a_breakpoint_removed_while_running_was_hit() {
    const SITE: u64 = 0x40;
    let mut harness = watch_harness(2);
    let stepping = harness.threads[0];
    let breakpoint = harness.add_breakpoint(SITE);
    harness.start_continue();
    {
        let inferior = harness.inferior();
        let active = inferior.run.execution_mut().expect("execution");
        let execution = active.id;
        active.kind = step_execution(
            stepping,
            StepKind::Advance,
            StepStart {
                plan_addresses: BTreeSet::from([VirtualAddress::new(SITE)]),
                targets: BTreeSet::from([VirtualAddress::new(SITE)]),
                ..StepStart::default()
            },
        );
        inferior
            .traps
            .plan_sites
            .insert(execution, BTreeSet::from([VirtualAddress::new(SITE)]));
        inferior
            .traps
            .breakpoints
            .get_mut(&VirtualAddress::new(SITE))
            .expect("the breakpoint's site")
            .owners
            .insert(BreakpointOwner::Plan(execution));
    }

    harness.published();
    harness.trace().take_actions();
    let mut edited = harness.edit(|reply| Edit::RemoveBreakpoint {
        id: breakpoint.id,
        reply,
    });

    harness.hit_at(stepping, SITE).expect("shared site trap");
    harness.settle_requested_stops();

    edited.try_recv().expect("reply").expect("edited");
    assert_eq!(
        harness.stopped(),
        Some((
            debug_thread_id(stepping),
            StopReason::Step {
                kind: StepKind::Advance
            }
        )),
        "the step ends at its own site"
    );
    let actions = harness.trace().take_actions();
    assert!(
        !actions.contains(&format!("step {stepping}")),
        "the step stops before the instruction its site covers: {actions:?}"
    );
    let inferior = harness.controller.session.inferior().expect("inferior");
    assert!(inferior.traps.breakpoints.is_empty(), "every trap is gone");
}

#[derive(Debug, Default)]
pub(super) struct ScriptedRuntime {
    pub(super) agent: Option<Arc<dyn crate::runtime_model::RuntimeAgent>>,
    internal: Vec<crate::runtime_model::HookPlace>,
    events: std::sync::Mutex<
        std::collections::VecDeque<std::result::Result<crate::runtime_model::HookEvent, Arc<str>>>,
    >,
    inspector_hook: Option<ImageAddress>,
    pub(super) inspector_endpoint: std::sync::Mutex<Option<ScriptedEndpoint>>,
}

type ScriptedEndpoint = std::result::Result<(std::net::SocketAddr, Arc<str>), Arc<str>>;

impl ScriptedRuntime {
    pub(super) fn inspected(hook: ImageAddress) -> Self {
        Self {
            inspector_hook: Some(hook),
            ..Self::default()
        }
    }

    fn reports(&self, event: std::result::Result<crate::runtime_model::HookEvent, Arc<str>>) {
        self.events.lock().expect("the script").push_back(event);
    }
}

impl crate::runtime_model::RuntimeModel for ScriptedRuntime {
    fn agent(&self) -> Option<&dyn crate::runtime_model::RuntimeAgent> {
        self.agent.as_deref()
    }

    fn tasks(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _start: u64,
        _limit: usize,
        _program_only: bool,
    ) -> crate::runtime_model::Partial<crate::runtime_model::TaskPage> {
        crate::runtime_model::Partial {
            value: crate::runtime_model::TaskPage {
                tasks: Vec::new(),
                next: None,
            },
            gaps: Vec::new(),
        }
    }

    fn thread_activity(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _thread: crate::ThreadId,
    ) -> crate::runtime_model::ThreadActivity {
        crate::runtime_model::ThreadActivity::Idle
    }

    fn task_context(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _task: crate::runtime_model::TaskRef,
    ) -> std::result::Result<Option<crate::runtime_model::TaskContext>, Arc<str>> {
        Ok(None)
    }

    fn thread_stacks(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _thread: crate::ThreadId,
    ) -> std::result::Result<Vec<(std::ops::Range<u64>, crate::StackSegment)>, Arc<str>> {
        Ok(Vec::new())
    }

    fn cross(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _thread: crate::ThreadId,
        _frame: &RegisterFile,
        _after_call: bool,
    ) -> std::result::Result<crate::runtime_model::Crossing, Arc<str>> {
        Ok(crate::runtime_model::Crossing::Stay)
    }

    fn signals(&self) -> crate::runtime_model::RuntimeSignals {
        crate::runtime_model::RuntimeSignals::default()
    }

    fn hooks(&self) -> &[crate::runtime_model::RuntimeHook] {
        &[]
    }

    fn exception(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _hook: ImageAddress,
        _registers: &RegisterFile,
    ) -> std::result::Result<crate::runtime_model::RuntimeException, Arc<str>> {
        Err("the script has no exceptions".into())
    }

    fn dynamic_value(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _representation: &str,
        _value: crate::runtime_model::StoredValue<'_>,
    ) -> Option<std::result::Result<crate::runtime_model::DynamicValue, Arc<str>>> {
        None
    }

    fn stack_mover(&self) -> Option<ImageAddress> {
        None
    }

    fn moving_task(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _registers: &RegisterFile,
    ) -> std::result::Result<u64, Arc<str>> {
        Err("the script moves no stacks".into())
    }

    fn task_stack(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _task: crate::runtime_model::TaskRef,
    ) -> std::result::Result<Option<std::ops::Range<u64>>, Arc<str>> {
        Ok(None)
    }

    fn call_out(
        &self,
        _entry: ImageAddress,
        _registers: &RegisterFile,
    ) -> Option<std::result::Result<VirtualAddress, Arc<str>>> {
        None
    }

    fn task_starters(&self) -> Vec<crate::runtime_model::TaskStarter> {
        Vec::new()
    }

    fn started_task(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _starter: ImageAddress,
        _registers: &RegisterFile,
    ) -> std::result::Result<Option<crate::runtime_model::StartedTask>, Arc<str>> {
        Err("the script starts no tasks".into())
    }

    fn task_noun(&self) -> &'static str {
        "task"
    }

    fn internal_hooks(&self) -> &[crate::runtime_model::HookPlace] {
        &self.internal
    }

    fn inspector_hook(&self) -> Option<ImageAddress> {
        self.inspector_hook
    }

    fn inspector_target(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _caller: VirtualAddress,
        _delegate: VirtualAddress,
    ) -> std::result::Result<Option<Arc<str>>, Arc<str>> {
        Ok(self.inspector_hook.map(|_| Arc::from("0f2b5c1e-uuid")))
    }

    fn inspector_endpoint(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
    ) -> std::result::Result<Option<(std::net::SocketAddr, Arc<str>)>, Arc<str>> {
        self.inspector_endpoint
            .lock()
            .expect("the script")
            .clone()
            .transpose()
    }

    fn inspector_agent(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
    ) -> std::result::Result<Option<(VirtualAddress, Arc<str>)>, Arc<str>> {
        Ok(self
            .inspector_hook
            .map(|_| (VirtualAddress::new(0x7000), Arc::from("0f2b5c1e-uuid"))))
    }

    fn inspector_message_received(&self) -> Option<ImageAddress> {
        self.inspector_hook.map(|_| ImageAddress::new(0x60))
    }

    fn inspector_received_matches(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _message: VirtualAddress,
        _expected: &[u8],
    ) -> std::result::Result<bool, Arc<str>> {
        Ok(true)
    }

    fn hook_event(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _hook: crate::runtime_model::HookPlace,
        _registers: &RegisterFile,
    ) -> std::result::Result<crate::runtime_model::HookEvent, Arc<str>> {
        self.events
            .lock()
            .expect("the script")
            .pop_front()
            .unwrap_or_else(|| Err("the script reports no more hits".into()))
    }

    fn resolve_breakpoint(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        spec: &BreakpointSpec,
    ) -> Option<std::result::Result<Vec<crate::ManagedPlace>, Arc<str>>> {
        let BreakpointSpec::Source { path, line } = spec else {
            return None;
        };

        let name = path.to_str()?;

        if name == "refused.scripted" {
            return Some(Err("the script refuses the file".into()));
        }

        name.ends_with(".scripted").then(|| {
            Ok(vec![crate::ManagedPlace::Line {
                path: name.into(),
                line: u32::try_from(line.get()).expect("a small line"),
            }])
        })
    }
}

pub(super) struct FlatUnwindInfo;

impl UnwindInfo for FlatUnwindInfo {
    fn cfa(
        &self,
        _address: ImageAddress,
        _registers: &RegisterFile,
        _memory: &mut dyn MemoryReader,
    ) -> std::result::Result<VirtualAddress, UnwindTermination> {
        Ok(VirtualAddress::new(0x1000))
    }

    fn unwind(
        &self,
        _address: ImageAddress,
        _registers: &RegisterFile,
        _memory: &mut dyn MemoryReader,
    ) -> std::result::Result<crate::unwind::UnwindStep, UnwindTermination> {
        Err(UnwindTermination::Complete)
    }
}

pub(super) fn scripted_runtime(
    harness: &WatchHarness,
    runtime: ScriptedRuntime,
) -> Arc<ScriptedRuntime> {
    let runtime = Arc::new(runtime);
    let image = Arc::clone(&harness.controller.modules.main.image);
    harness
        .controller
        .runtimes
        .models
        .borrow_mut()
        .insert(image.id(), vec![Ok(Arc::clone(&runtime) as _)]);
    runtime
}

#[test]
fn a_runtimes_writes_are_made_only_to_the_memory_it_read() {
    let mut harness = watch_harness(2);
    let pid = harness.inferior().memory_thread();
    let write = |address: u64, expected: &[u8], bytes: &[u8]| crate::runtime_model::RuntimeWrite {
        address: VirtualAddress::new(address),
        expected: expected.to_vec(),
        bytes: bytes.to_vec(),
    };
    harness.store(0x6000, 0x0807_0605_0403_0201);
    harness.store(0x6008, 0x1817_1615_1413_1211);
    harness.add_breakpoint(0x40);
    harness.trace().take_actions();

    let refused = super::writes::write_for_runtime(
        &mut harness.controller,
        &[
            write(0x6000, &[1, 2], &[0xaa, 0xbb]),
            write(0x6008, &[0x99], &[0xcc]),
        ],
    );
    assert!(
        refused
            .as_ref()
            .is_err_and(|reason| reason.contains("0x6008") && reason.contains("no longer holds")),
        "{refused:?}"
    );
    assert!(
        !harness
            .trace()
            .take_actions()
            .iter()
            .any(|action| action.starts_with("write_word")),
        "nothing is written"
    );

    super::writes::write_for_runtime(
        &mut harness.controller,
        &[
            write(0x6000, &[1, 2], &[0xaa, 0xbb]),
            write(0x6009, &[0x12], &[0xcc]),
        ],
    )
    .expect("the writes are made");
    let actions = harness.trace().take_actions();

    for expected in [
        format!("write_word {pid} 0x6000 0x80706050403bbaa"),
        format!("write_word {pid} 0x6008 0x181716151413cc11"),
    ] {
        assert!(actions.contains(&expected), "{expected} in {actions:?}");
    }

    let original = harness.inferior().traps.breakpoints[&VirtualAddress::new(0x40)].original_byte;
    super::writes::write_for_runtime(
        &mut harness.controller,
        &[write(0x40, &[original], &[0x55])],
    )
    .expect("the hidden byte is written");
    assert_eq!(
        harness.inferior().traps.breakpoints[&VirtualAddress::new(0x40)].original_byte,
        0x55
    );

    harness.start_continue();
    assert!(
        super::writes::write_for_runtime(&mut harness.controller, &[write(0x6000, &[0xaa], &[1])])
            .is_err()
    );
}

#[test]
fn a_dropped_watch_hit_during_a_repair_publishes_no_earlier_stop_again() {
    let mut harness = watch_harness(2);
    let [first, second] = harness.threads[..] else {
        unreachable!("two threads");
    };

    let watchpoint = harness.add(0xd000, 8).expect("armed");
    harness.add_breakpoint(HIT_SITE);
    harness.start_continue();
    harness.hit_at(first, HIT_SITE).expect("first hit");
    harness.hit_at(second, HIT_SITE).expect("second hit");
    assert!(matches!(
        harness.stopped(),
        Some((_, StopReason::Breakpoint { .. }))
    ));
    harness.trace().take_actions();

    harness.resume().expect("resume");
    assert_eq!(
        harness.trace().take_actions(),
        [
            format!("remove_site {HIT_SITE:#x}"),
            format!("step {first}")
        ]
    );

    let mut removed = harness.edit(|reply| Edit::RemoveWatchpoint {
        id: watchpoint.id,
        reply,
    });
    harness
        .trap(first, libc::TRAP_TRACE, STEPPED_SLOT_ZERO)
        .expect("repair step");
    harness.settle_requested_stops();
    removed.try_recv().expect("reply").expect("removed");

    let published = harness.published();
    assert!(
        !published
            .iter()
            .any(|event| matches!(event, DebuggerEvent::InferiorStopped { .. })),
        "only the dropped hit could stop: {published:?}"
    );
    let actions = harness.trace().take_actions();
    assert!(
        actions.ends_with(&[
            format!("remove_site {HIT_SITE:#x}"),
            format!("step {second}")
        ]),
        "the second thread steps over the trap next: {actions:?}"
    );
}

#[test]
fn a_thread_an_internal_stop_cannot_arm_stops_visibly() {
    let mut harness = watch_harness(2);
    let [first, second] = harness.threads[..] else {
        unreachable!("two threads");
    };

    let kept = harness.add(0x9000, 8).expect("arm");
    let removed = harness.add(0xa000, 8).expect("arm");
    harness.start_continue();
    harness.published();
    harness.inferior().thread_mut(second).expect("thread").armed = None;
    harness.trace().refuse(second, 0, Errno::ENOSPC);
    harness.trace().take_actions();

    let mut reply = harness.edit(|reply| Edit::RemoveWatchpoint {
        id: removed.id,
        reply,
    });
    harness.settle_requested_stops();
    reply.try_recv().expect("reply").expect("removed");

    let actions = harness.trace().take_actions();
    assert!(
        !actions
            .iter()
            .any(|action| action.starts_with("kill") || action.starts_with("detach")),
        "{actions:?}"
    );
    assert!(
        harness.published().iter().any(|event| matches!(
            event,
            DebuggerEvent::InferiorStopped {
                thread_id,
                reason: StopReason::WatchpointArmFailed { .. },
                ..
            } if *thread_id == debug_thread_id(second)
        )),
        "the thread that can't be armed is stopped visibly"
    );
    let inferior = harness.controller.session.inferior().expect("inferior");
    assert!(
        inferior
            .threads
            .values()
            .all(|thread| thread.state == NativeThreadState::Stopped)
    );
    let _ = (first, kept);
}

fn word(value: u64) -> Arc<[u8]> {
    Arc::from(value.to_le_bytes())
}

const STEPPED_SLOT_ZERO: u64 = debug_registers::STATUS_IDLE | 1 << 14 | 0b1;

#[test]
fn a_store_that_changes_nothing_resumes_only_its_own_thread() {
    let mut harness = watch_harness(2);
    let [first, second] = harness.threads[..] else {
        unreachable!("two threads");
    };

    harness.store(0x1_3000, 7);
    let watchpoint = harness
        .add_watching(0x1_3000, 8, WatchAccess::Change)
        .expect("arm");

    assert_eq!(harness.trace().registers_of(first)[7], 0x90001);
    harness.start_continue();
    harness.published();
    harness.trace().take_actions();

    harness.watch_trap(first, 0b1).expect("unchanged store");
    let actions = harness.trace().take_actions();
    assert_eq!(
        actions.last(),
        Some(&format!("continue {first} None")),
        "{actions:?}"
    );
    assert!(
        !actions
            .iter()
            .any(|action| action.starts_with("request_stop")),
        "no sibling stops for a store that changed nothing: {actions:?}"
    );
    assert_eq!(harness.published(), []);
    let inferior = harness.controller.session.inferior().expect("inferior");
    assert!(inferior.run.barrier().is_none());
    assert!(inferior.threads.values().all(|thread| {
        thread.state == NativeThreadState::Running && thread.watch_hits.is_empty()
    }));

    harness.store(0x1_3000, 9);
    harness.watch_trap(second, 0b1).expect("changing store");
    harness.settle_requested_stops();
    assert_eq!(
        harness.public_reason(),
        Some(StopReason::Watchpoint {
            hits: Arc::from([WatchpointHit {
                watchpoint: watchpoint.id,
                thread: debug_thread_id(second),
                hit_count: 1,
                previous: Some(word(7)),
                current: Some(word(9)),
                previous_value: None,
                current_value: None,
            }]),
        })
    );
}

#[test]
fn an_unchanged_store_while_stepping_over_a_breakpoint_finishes_the_repair_and_runs_on() {
    for (code, status) in [
        (libc::TRAP_TRACE, STEPPED_SLOT_ZERO),
        (TRAP_HARDWARE_BREAKPOINT, debug_registers::STATUS_IDLE | 0b1),
    ] {
        let mut harness = repairing_harness();
        let [repairing, waiting] = harness.threads[..] else {
            unreachable!("two threads");
        };

        harness.store(0x1_6000, 7);
        harness.thread(repairing).state = NativeThreadState::Stopped;
        harness
            .add_watching(0x1_6000, 8, WatchAccess::Change)
            .expect("arm");
        harness.thread(repairing).state = NativeThreadState::Running;
        harness.trace().take_actions();
        harness.published();

        harness.trap(repairing, code, status).expect("repair step");
        let actions = harness.trace().take_actions();
        assert!(
            actions.ends_with(&[
                "reinstall_site 0x40".to_owned(),
                format!("continue {repairing} None"),
                format!("continue {waiting} None"),
            ]),
            "{code}: {actions:?}"
        );
        assert_eq!(harness.published(), []);
        let inferior = harness.controller.session.inferior().expect("inferior");
        assert!(!inferior.repair_under_way());
        assert_eq!(inferior.threads[&repairing].trap, AtTrap::Clear);
    }
}

#[test]
fn a_failed_read_of_watched_bytes_is_an_error_rather_than_a_change() {
    let mut harness = watch_harness(2);
    let [first, second] = harness.threads[..] else {
        unreachable!("two threads");
    };

    let is_eperm = |error: &Error| {
        matches!(
            error,
            Error::Backend(error)
                if matches!(error.downcast_ref::<LinuxError>(), Some(LinuxError::System(Errno::EPERM)))
        )
    };

    harness.store(0x1_9000, 7);

    harness.trace().vanished.borrow_mut().insert(first);
    let watchpoint = harness
        .add_watching(0x1_9000, 8, WatchAccess::Change)
        .expect("arm");
    harness.trace().vanished.borrow_mut().clear();
    assert_eq!(
        harness
            .controller
            .session
            .inferior()
            .expect("inferior")
            .traps
            .watch
            .watchpoints[&watchpoint.id]
            .observed,
        Some(word(7))
    );

    harness.trace().read_failure.replace(Some(Errno::EPERM));
    let registers = harness.trace().registers_of(first);
    let error = harness
        .add_watching(0x1_a000, 8, WatchAccess::Change)
        .expect_err("unread baseline");
    assert!(is_eperm(&error), "{error:?}");
    assert_eq!(harness.trace().registers_of(first), registers);

    let error = harness.resume().expect_err("unread baseline");
    assert!(is_eperm(&error), "{error:?}");

    harness.start_continue();
    harness.published();
    let error = harness.watch_trap(second, 0b1).expect_err("unread store");
    assert!(is_eperm(&error), "{error:?}");
    assert_eq!(harness.published(), []);
}

fn repairing_harness() -> WatchHarness {
    repairing_harness_of(0)
}

fn repairing_harness_of(repairing: usize) -> WatchHarness {
    let mut harness = watch_harness(2);
    harness.add_breakpoint(0x40);
    harness.start_continue();
    let (repairing, waiting) = (harness.threads[repairing], harness.threads[1 - repairing]);
    let site = VirtualAddress::new(0x40);
    let inferior = harness.inferior();
    inferior
        .traps
        .breakpoints
        .get_mut(&site)
        .expect("site")
        .trap = Trap::Lifted(Lift::Repair);
    inferior.thread_mut(repairing).expect("thread").trap = AtTrap::Repairing { at: site };

    inferior.thread_mut(waiting).expect("thread").state = NativeThreadState::Stopped;
    harness.trace().take_actions();
    harness.published();
    harness
}

#[test]
fn an_exiting_thread_is_not_stepped_over_its_breakpoint() {
    let mut harness = repairing_harness_of(0);
    let (finished, exiting) = (harness.threads[0], harness.threads[1]);
    let inferior = harness.inferior();
    let thread = inferior.thread_mut(exiting).expect("thread");
    thread.trap = AtTrap::MustStepOver {
        at: VirtualAddress::new(0x40),
    };
    thread.state = NativeThreadState::Exiting;
    harness.trace().killed.borrow_mut().insert(exiting);
    harness.trace().take_actions();

    harness
        .trap(finished, libc::TRAP_TRACE, debug_registers::STATUS_IDLE)
        .expect("the first repair finishes");
    let actions = harness.trace().take_actions();
    assert!(
        !actions
            .iter()
            .any(|action| action == &format!("step {exiting}")),
        "{actions:?}"
    );
    assert!(
        actions.contains(&"reinstall_site 0x40".to_owned()),
        "{actions:?}"
    );
}

fn deliver(harness: &mut WatchHarness, pid: Pid, signal: Signal) {
    harness.trace().set_siginfo(pid, libc::SI_USER, Some(1));
    harness
        .controller
        .process_wait(WaitEvent::Stopped(pid, signal))
        .expect("signal stop");
}

#[test]
fn a_quiet_signal_during_a_repair_runs_its_handler_before_the_repair() {
    let mut harness = repairing_harness();
    let (repairing, waiting) = (harness.threads[0], harness.threads[1]);
    let alarm = Signal::new(libc::SIGALRM).expect("SIGALRM");

    deliver(&mut harness, repairing, alarm);

    assert_eq!(
        harness.trace().take_actions(),
        [
            "reinstall_site 0x40".to_owned(),
            format!("continue {repairing} Some({alarm:?})"),
        ]
    );
    assert_eq!(
        harness.thread(repairing).retrap,
        Some(VirtualAddress::new(0x40))
    );
    assert_eq!(harness.thread(waiting).state, NativeThreadState::Stopped);

    harness.hit_at(repairing, 0x40).expect("re-trap");
    assert_eq!(
        harness.trace().take_actions(),
        [
            format!("set_registers {repairing} rip=0x40"),
            "remove_site 0x40".to_owned(),
            format!("step {repairing}"),
        ]
    );
    harness
        .trap(repairing, libc::TRAP_TRACE, debug_registers::STATUS_IDLE)
        .expect("repair step");
    assert_eq!(
        harness.trace().take_actions(),
        [
            "reinstall_site 0x40".to_owned(),
            format!("continue {repairing} None"),
            format!("continue {waiting} None"),
        ]
    );
    assert!(
        !harness
            .published()
            .iter()
            .any(|event| matches!(event, DebuggerEvent::InferiorStopped { .. }))
    );
}

#[test]
fn threads_ending_before_their_announcement_never_become_live() {
    let mut harness = watch_harness(2);
    let (leader, sibling) = (harness.threads[0], harness.threads[1]);
    let tgid = harness
        .controller
        .session
        .inferior()
        .expect("inferior")
        .tgid;
    harness.start_continue();
    harness.trace().take_actions();
    let unannounced = Pid::from_raw(5009);

    harness
        .event(unannounced, libc::PTRACE_EVENT_EXIT)
        .expect("an unannounced thread's exit event");
    harness
        .controller
        .process_wait(WaitEvent::Exited(unannounced, 0))
        .expect("an unannounced thread's exit");
    *harness.trace().clone.borrow_mut() = Some((unannounced, tgid));
    harness
        .event(leader, libc::PTRACE_EVENT_CLONE)
        .expect("the late announcement");
    assert!(
        !harness
            .controller
            .session
            .inferior()
            .expect("inferior")
            .threads
            .contains_key(&unannounced),
        "an ended thread became live"
    );
    assert_eq!(
        harness.trace().take_actions(),
        [
            format!("continue {unannounced} None"),
            format!("continue {leader} None"),
        ]
    );

    harness.trace().vanished.borrow_mut().insert(sibling);
    harness
        .event(sibling, libc::PTRACE_EVENT_EXIT)
        .expect("a released exit event");

    harness.published();
    harness
        .controller
        .process_wait(WaitEvent::Exited(leader, 0))
        .expect("the leader's exit");
    assert!(harness.controller.session.inferior().is_none());
    assert!(harness.published().iter().any(|event| matches!(
        event,
        DebuggerEvent::InferiorExited {
            status: ExitStatus::Code(0),
            ..
        }
    )));
}

#[test]
fn a_step_whose_thread_exits_while_an_edit_drops_the_other_reason_ends_in_its_exit() {
    let mut harness = watch_harness(2);
    let (other, stepping) = (harness.threads[0], harness.threads[1]);
    let breakpoint = harness.add_breakpoint(0x40);
    harness.start_continue();
    let inferior = harness.inferior();
    inferior.run.execution_mut().expect("an execution").kind = step_execution(
        stepping,
        StepKind::OverSource,
        StepStart {
            activation: Some(StackView::thread(stepping).activation(VirtualAddress::new(0x7000))),
            ..StepStart::default()
        },
    );
    harness.published();

    let mut removed = harness.edit(|reply| Edit::RemoveBreakpoint {
        id: breakpoint.id,
        reply,
    });
    harness.hit_at(other, 0x40).expect("breakpoint trap");
    harness
        .controller
        .process_wait(WaitEvent::Exited(stepping, 0))
        .expect("the stepping thread's exit is handled");
    removed.try_recv().expect("reply").expect("removed");

    assert_eq!(
        harness.public_reason(),
        Some(StopReason::ThreadExited {
            thread_id: debug_thread_id(stepping),
            status: ExitStatus::Code(0),
        })
    );
    assert!(
        !harness.trace().took("kill"),
        "the program must not be killed"
    );
}

#[test]
fn an_interrupt_refused_with_eio_means_gone_only_for_a_thread_that_exited() {
    let mut exited = std::process::Command::new("true")
        .spawn()
        .expect("spawn a process");
    let pid = Pid::from_raw(i32::try_from(exited.id()).expect("pid fits i32"));
    let stat = format!("/proc/{pid}/stat");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);

    while !std::fs::read_to_string(&stat).is_ok_and(|stat| {
        stat.rsplit_once(')')
            .and_then(|(_, fields)| fields.split_whitespace().next())
            == Some("Z")
    }) {
        assert!(std::time::Instant::now() < deadline, "{pid} did not exit");
        thread::yield_now();
    }

    let gone = interrupt_outcome(pid, Err(Errno::EIO));
    exited.wait().expect("reap the process");
    assert!(!gone.expect("an exited thread is gone"));

    assert!(interrupt_outcome(nix::unistd::gettid(), Err(Errno::EIO)).is_err());
}

#[test]
fn a_trap_reported_after_its_site_was_removed_runs_on() {
    let mut harness = watch_harness(2);
    let [first, _] = harness.threads[..] else {
        panic!("two threads");
    };

    harness.start_continue();
    harness
        .inferior()
        .traps
        .former_sites
        .insert(VirtualAddress::new(HIT_SITE), 0x90);
    harness.trace().take_actions();

    harness.hit(first).expect("late trap");
    let actions = harness.trace().take_actions();
    assert_eq!(
        actions,
        [
            format!("set_registers {first} rip={HIT_SITE:#x}"),
            format!("continue {first} None"),
        ],
        "{actions:?}"
    );
    assert_eq!(harness.published_stops(), 0);
}

#[test]
fn a_pause_waits_only_for_threads_that_will_report() {
    use NativeThreadState::{Exiting, Starting, Stopped};
    for (leader_state, worker_state) in
        [(Exiting, Stopped), (Exiting, Starting), (Stopped, Exiting)]
    {
        let mut harness = watch_harness(2);
        let [leader, worker] = harness.threads[..] else {
            panic!("two threads");
        };

        harness.start_continue();
        harness.thread(leader).state = leader_state;
        harness.thread(worker).state = worker_state;

        if leader_state == Exiting {
            harness.trace().killed.borrow_mut().insert(leader);
        }

        super::run_control::begin_pause(&mut harness.controller, process_id(leader))
            .expect("the pause is accepted");
        let presenting = match worker_state {
            Stopped => worker,
            Starting => {
                assert_eq!(harness.public_reason(), None);
                harness.trace().set_siginfo(worker, libc::SI_USER, Some(0));
                harness
                    .controller
                    .process_wait(WaitEvent::Stopped(worker, Signal::SIGSTOP))
                    .expect("the worker's first stop");
                worker
            }
            _ => {
                assert_eq!(harness.public_reason(), None);
                harness
                    .controller
                    .process_wait(WaitEvent::Exited(worker, 0))
                    .expect("the worker exits");
                leader
            }
        };

        assert_eq!(
            harness.stopped(),
            Some((debug_thread_id(presenting), StopReason::Pause)),
            "{leader_state:?} {worker_state:?}"
        );
    }
}

#[test]
fn glibc_signal_trampoline_expressions_find_the_kernels_saved_registers() {
    use crate::unwind::x86_64::{SIGCONTEXT_REGISTERS, UCONTEXT_MCONTEXT};

    struct Saved(BTreeMap<u64, u64>);

    impl MemoryReader for Saved {
        fn read_u64(&mut self, address: VirtualAddress) -> Option<u64> {
            self.0.get(&address.get()).copied()
        }
    }

    let libraries = std::env::var_os("GLIBC_LIBRARIES").expect("the flake names glibc");
    let debug = crate::debug_info::load_module(
        &std::path::Path::new(&libraries).join("libc.so.6"),
        crate::ModuleImageId::new(1),
        &crate::debug_info::DebugFileSearch::default(),
    )
    .expect("load libc");
    let trampoline = debug
        .image
        .symbols_named("__restore_rt")
        .next()
        .expect("glibc's signal trampoline")
        .address();

    let stack = 0x7fff_0000_u64;
    let expected: Vec<_> = SIGCONTEXT_REGISTERS
        .iter()
        .enumerate()
        .map(|(slot, &register)| (register, 0x1000 + slot as u64 * 0x11))
        .collect();
    let mut memory = Saved(
        expected
            .iter()
            .enumerate()
            .map(|(slot, &(_, value))| (stack + UCONTEXT_MCONTEXT + 8 * slot as u64, value))
            .collect(),
    );
    let registers = RegisterFile::new([
        (crate::unwind::STACK_POINTER, stack),
        (crate::unwind::PROGRAM_COUNTER, trampoline.get()),
    ]);
    let step = debug
        .unwind
        .unwind(trampoline, &registers, &mut memory)
        .expect("glibc's CFI unwinds its trampoline");
    assert!(
        step.signal_frame,
        "the trampoline's CIE marks a signal frame"
    );

    for (register, value) in expected {
        assert_eq!(
            step.registers.get(register),
            Some(value),
            "DWARF register {register}"
        );
    }
}

impl WatchHarness {
    fn follow_forks(&mut self, child: Pid) -> Arc<super::follow::Following> {
        let following = Arc::new(super::follow::Following::new(super::follow::Policy {
            policy: crate::FollowPolicy::default(),
            launched: None,
        }));
        super::follow::join_group(
            &mut self.controller,
            super::follow::Membership {
                following: Arc::clone(&following),
                root: true,
                parent: None,
                settings_taken: 0,
            },
        );
        self.trace().clone.replace(Some((child, child)));
        following
    }
}

#[test]
fn a_followed_fork_child_is_scrubbed_and_handed_over_still_traced_whichever_stop_comes_first() {
    for child_first in [false, true] {
        let mut harness = hit_harness(1, ">=1");
        let parent = harness.threads[0];
        let child = Pid::from_raw(6000);
        let following = harness.follow_forks(child);
        let fork = WaitEvent::PtraceEvent(parent, Signal::SIGTRAP, libc::PTRACE_EVENT_FORK);
        let first_stop = WaitEvent::Stopped(child, Signal::SIGSTOP);
        let order = if child_first {
            [first_stop, fork]
        } else {
            [fork, first_stop]
        };

        for status in order {
            assert!(harness.controller.handle_wait(status));
        }

        let actions = harness.trace().take_actions();
        let touched = actions
            .iter()
            .filter(|action| action.contains(&child.to_string()))
            .collect::<Vec<_>>();
        assert_eq!(
            touched,
            [&format!("write_word {child} {HIT_SITE:#x} 0x90")],
            "child first: {child_first}: {actions:?}"
        );
        assert_eq!(following.take_forks(), [(child, parent, false)]);
        assert_eq!(harness.thread(parent).state, NativeThreadState::Running);
    }
}

#[test]
fn a_handed_over_child_is_not_taken_for_a_lost_one_as_its_parent_exits() {
    let mut harness = hit_harness(1, ">=1");
    let parent = harness.threads[0];
    let child = Pid::from_raw(6000);
    let following = harness.follow_forks(child);
    for status in [
        WaitEvent::PtraceEvent(parent, Signal::SIGTRAP, libc::PTRACE_EVENT_FORK),
        WaitEvent::Stopped(child, Signal::SIGSTOP),
    ] {
        assert!(harness.controller.handle_wait(status));
    }
    assert_eq!(following.take_forks().len(), 1);
    harness.trace().take_actions();

    harness.trace().traced_children.borrow_mut().push(child);
    for status in [
        WaitEvent::PtraceEvent(parent, Signal::SIGTRAP, libc::PTRACE_EVENT_EXIT),
        WaitEvent::Exited(parent, 0),
    ] {
        harness.controller.handle_wait(status);
    }

    let actions = harness.trace().take_actions();
    assert!(
        !actions
            .iter()
            .any(|action| action.contains(&child.to_string())),
        "{actions:?}"
    );
    assert!(harness.controller.session.inferior().is_none());
    assert!(!matches!(
        harness.controller.session,
        Session::Draining { .. }
    ));
}

struct FixedCfaUnwindInfo;

impl UnwindInfo for FixedCfaUnwindInfo {
    fn cfa(
        &self,
        _address: ImageAddress,
        _registers: &RegisterFile,
        _memory: &mut dyn MemoryReader,
    ) -> std::result::Result<VirtualAddress, UnwindTermination> {
        Ok(VirtualAddress::new(0x7000))
    }

    fn unwind(
        &self,
        _address: ImageAddress,
        _registers: &RegisterFile,
        _memory: &mut dyn MemoryReader,
    ) -> std::result::Result<crate::unwind::UnwindStep, UnwindTermination> {
        Err(UnwindTermination::Complete)
    }
}

fn escape_step_harness(sites: &[u64]) -> WatchHarness {
    let mut harness = watch_harness(2);
    let leader = harness.threads[0];
    let sibling = harness.threads[1];
    let execution = ExecutionId::new(2);
    let escape = sites
        .iter()
        .copied()
        .map(VirtualAddress::new)
        .collect::<BTreeSet<_>>();

    let controller = &mut harness.controller;
    let unwind: Arc<dyn UnwindInfo> = Arc::new(FixedCfaUnwindInfo);
    controller.modules.main.unwind = Arc::clone(&unwind);
    if let Some(main) = controller
        .modules
        .loaded
        .get_mut(&controller.modules.main.id)
    {
        main.unwind = unwind;
    }
    let inferior = controller.session.inferior_mut().expect("inferior");
    for &site in &escape {
        controller
            .ptrace
            .install_breakpoint(
                leader,
                &mut inferior.traps.breakpoints,
                site,
                BreakpointOwner::Plan(execution),
            )
            .expect("escape site");
    }
    inferior.traps.plan_sites.insert(execution, escape.clone());
    inferior.run = RunPhase::running(ActiveExecution {
        id: execution,
        kind: step_execution(
            leader,
            StepKind::IntoSource,
            StepStart {
                escape,
                ..StepStart::default()
            },
        ),
        scope: ResumeScope::Process(process_id(inferior.tgid)),
        resume_threads: BTreeSet::from([leader, sibling]),
    });

    for pid in [leader, sibling] {
        let thread = harness.thread(pid);
        thread.state = NativeThreadState::Running;
        thread.reason = None;
    }

    harness.trace().take_actions();
    harness
}

#[test]
fn reaching_an_escape_site_during_a_sibling_barrier_clears_traps_and_resumes_stepping() {
    let site = 0x30;
    let mut harness = escape_step_harness(&[site]);
    let leader = harness.threads[0];
    let sibling = harness.threads[1];

    harness.hit_at(sibling, site).expect("sibling hit");
    assert!(
        harness
            .controller
            .session
            .inferior()
            .expect("inferior")
            .run
            .barrier()
            .is_some(),
        "sibling hit starts a repair barrier"
    );
    harness.trace().take_actions();

    harness
        .hit_at(leader, site)
        .expect("stepping thread hits escape site during barrier");

    let inferior = harness.controller.session.inferior().expect("inferior");
    assert!(
        !inferior
            .traps
            .breakpoints
            .contains_key(&VirtualAddress::new(site)),
        "the escape site stayed installed after the stepping thread reached it"
    );
    assert!(inferior.run.barrier().is_none());
    assert_eq!(harness.thread(leader).trap, AtTrap::Clear);
    assert_eq!(harness.thread(sibling).trap, AtTrap::Clear);
    assert_eq!(harness.thread(leader).state, NativeThreadState::Running);
    assert_eq!(harness.thread(sibling).state, NativeThreadState::Running);

    assert_eq!(
        harness.trace().take_actions(),
        [
            format!("set_registers {leader} rip={site:#x}"),
            format!("remove_site {site:#x}"),
            format!("step {leader}"),
            format!("continue {sibling} None"),
        ]
    );
}
