//! Linux `x86_64` `ptrace` debugger backend.
//!
//! Each debugged process is driven by a `Controller<P>` hosted on the single OS tracer
//! thread (`tracer.rs`). Parameterizing over `InspectionOps` and `LinuxTraceOps` lets the
//! same controller logic run against live `ptrace`, deterministic `FakeTrace` tests,
//! and post-mortem core dumps.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread::{self, JoinHandle};

pub use inspector::InspectorMessage;
use nix::unistd::Pid;
use run_phase::{RunPhase, StopBarrier};
use session::{Orphans, Session, Shutdown};
pub use signals::{Signal, WaitEvent};
use tokio::sync::{mpsc, watch};

use crate::debug_info::DebugInfo;
use crate::protocol::{
    ExceptionInfo, ExecutionId, ProcessId, Reply, Request, StopId, WatchAccess,
    WatchpointCapabilities,
};

use crate::{
    Error, ExecutionContext, LoadedModule, ModuleImage, Result, StackFrameId,
    ThreadId as DebugThreadId,
};

use super::{ControllerChannels, ControllerMessage, EventSender, Executable, FileIdentity};
pub use arch::{BREAKPOINT_OPCODE, FloatingRegisters, Registers};
use classify::is_superseded;
use memory::MemoryAccessError;
use modules::{loader_link_maps, mapped_module_load_bias, module_mappings};
use native::{InspectionOps, LinuxPtrace, LinuxTraceOps};
pub use proc_status::{Asleep, ThreadFiles};
pub(crate) use tls::CLibrary;
pub use tls::RunningTls;

pub(crate) use crate::inspect::activation;
mod agent_files;
mod alarm;
pub(crate) mod arch;
mod assignments;
pub(crate) use crate::inspect::async_frames;
pub use async_frames::resume_address;
mod awaits;
pub mod bpf;
mod breakpoints;
mod catchpoints;
mod cdp;
mod classify;
pub(crate) mod code_copies;
pub(crate) use crate::arch::debug_registers;
pub(crate) use crate::core_file::elf as core_dump;
pub(crate) use crate::core_file::files as core_files;
mod evaluation;
mod exceptions;
mod follow;
pub(crate) use crate::inspect::frames;
pub(crate) use crate::inspect::holdings;
mod indirect;
pub(crate) mod inspector;
mod internal_stops;
mod interpreted_watches;
mod invariants;
mod jit_objects;
mod language_exceptions;
mod libraries;
mod lifecycle;
mod loops;
mod managed;
mod memory;
mod modules;
pub(crate) mod native;
mod new_task;
mod node_launch;
mod panic_release;
pub mod perf;
pub(crate) mod post_mortem;
pub(crate) use crate::inspect::presentation;
mod proc_status;
mod process_names;
mod python_launch;
pub(crate) mod reaped;
mod returns;
mod run_control;
mod run_phase;
mod runtime_agents;
mod runtime_steps;
pub(crate) use crate::inspect::runtimes;
mod session;
pub(crate) mod signals;
mod stack_watches;
mod step_targets;
mod stepping;
mod sub_engines;
mod sys;
pub mod syscalls;
pub(crate) mod tls;
mod tracer;
pub(crate) mod trap;
pub(crate) mod vdso;
mod wait_hub;
mod watchpoints;
mod writes;

pub(crate) use crate::inspect::{PublicStop, StopCaches, allocate_stop_id, selected_frame};

pub use follow::{Capacity, GroupNotice, Joined, Started, program_runtime};

pub fn trace_on_exec(command: &mut std::process::Command) {
    sys::before_exec(
        command,
        sys::BeforeExec {
            dies_with_parent: true,
            traced: true,
            ..sys::BeforeExec::default()
        },
    );
}
pub use post_mortem::{PostMortemSession, open_core};

pub use process_names::processes_named;

pub fn fuzz_core_dump(data: &[u8]) {
    core_dump::fuzz(data);
}

pub fn running_thread_pointers(pid: u32) -> std::result::Result<Vec<(u32, u64)>, String> {
    let pid = i32::try_from(pid).map_err(|_| format!("process {pid} has no Linux id"))?;
    Ok(tls::running_thread_pointers(Pid::from_raw(pid))?
        .into_iter()
        .filter_map(|(tid, pointer)| Some((u32::try_from(tid).ok()?, pointer)))
        .collect())
}

pub fn thread_start_time(process: crate::model::Pid, thread: crate::model::Tid) -> Option<u64> {
    proc_status::thread_start_time(process, thread)
}

pub fn process_exited(process: crate::model::Pid) -> bool {
    proc_status::process_exited(process)
}

pub fn process_start_time(process: i32) -> Option<u64> {
    proc_status::process_start_time(process)
}

pub fn target_thread_ids(
    process: u32,
    threads: &[u32],
) -> Vec<(u32, crate::runtime_model::TargetThreadId)> {
    proc_status::target_thread_ids(process, threads)
}

pub fn target_thread_id(process: u32, thread: u32) -> Option<crate::runtime_model::TargetThreadId> {
    proc_status::target_thread_id(process, thread)
}

const WATCH_SLOTS: u32 = 4;
const _: () = assert!(WATCH_SLOTS as usize == debug_registers::SLOT_COUNT);

pub fn watchpoint_capabilities() -> WatchpointCapabilities {
    WatchpointCapabilities {
        slots: WATCH_SLOTS,
        max_slot_bytes: debug_registers::MAX_SLOT_BYTES,
        access: Arc::from([
            WatchAccess::Change,
            WatchAccess::Write,
            WatchAccess::ReadWrite,
        ]),
    }
}

const CONTROLLER_THREAD_NAME: &str = "microscope-controller";
const WAITER_THREAD_NAME: &str = "microscope-waitpid";
const TRAP_UNKNOWN: i32 = 5;
const TRAP_HARDWARE_BREAKPOINT: i32 = 4;
pub(crate) const MAX_LOGICAL_MEMORY_READ: usize = 1024 * 1024;
pub(crate) const MAX_PUBLIC_MEMORY_READ: u64 = 64 * 1024;
pub(crate) const MAX_VALUE_CHILD_PAGE_LIMIT: u32 = 256;

static LINUX_SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn backend_error(error: LinuxError) -> Error {
    Error::backend(error)
}

pub(crate) fn process_id(pid: Pid) -> ProcessId {
    ProcessId::new(u64::from(pid.as_raw().unsigned_abs()))
}

pub(crate) fn debug_thread_id(pid: Pid) -> DebugThreadId {
    DebugThreadId::new(u64::from(pid.as_raw().unsigned_abs()))
}

pub(crate) fn debug_pid(thread: DebugThreadId) -> Result<Pid> {
    i32::try_from(thread.get())
        .ok()
        .filter(|tid| *tid > 0)
        .map(Pid::from_raw)
        .ok_or(Error::UnknownThread(thread))
}

fn exception_info(signal: Signal) -> ExceptionInfo {
    ExceptionInfo::new(signal.code(), signal.to_string())
}

fn pending_exception_info(pending: PendingSignal) -> ExceptionInfo {
    ExceptionInfo::new(
        pending.signal.code(),
        signals::describe(
            &pending.signal.name(),
            pending.signal.number(),
            pending.code,
            pending.fault_address,
            pending.sender,
        ),
    )
}
mod dispatch;
mod types;
use dispatch::{
    scoped_threads, validate_image_current, validate_process, validate_public_stop,
    validate_resumable, validate_stopped_thread,
};
pub use types::{
    ActiveExecution, BreakpointOwner, BreakpointSite, Inferior, LinuxError, NativeThreadState,
    SessionLease, SignalMetadata, TraceThread, Waiter, WatchRecord, WatchState,
};
use types::{
    ActiveKind, ClassifiedStop, Edit, EpilogueTraversal, ExpectedStop, InferiorOrigin,
    PendingSignal, RawStopRecord, Resume, ResumeGuard, ReturnTraversal, StepOwner, StepStart,
    Terminating, Tracked, VforkWindow, WaiterThread, steps_instructions,
};
pub(crate) use types::{MainProgram, MessageInbox, RuntimeModule};

pub struct Controller<P: InspectionOps> {
    _lease: SessionLease,

    pub(super) modules: sub_engines::ModuleRegistry,
    pub(super) traps: sub_engines::TrapManager,
    pub(super) steps: sub_engines::StepEngine,
    pub(super) runtimes: sub_engines::RuntimeCoordinator,

    pub(crate) inbox: MessageInbox,
    alarm: RefCell<Option<alarm::AlarmThread>>,
    views: presentation::Views,
    message_sender: mpsc::Sender<ControllerMessage>,
    events: EventSender,
    ptrace: P,
    pub session: Session,
    pub shutdown: Option<Shutdown>,
    ending: Ending,
    group: Option<follow::Membership>,
    revision: u64,
    messages_served: u64,

    #[cfg(debug_assertions)]
    panic_after: Option<String>,

    #[cfg(debug_assertions)]
    waiter_panic_after: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ending {
    Kill,

    Release,
}

enum Start {
    Launch(crate::LaunchOptions, Reply<ExecutionId>),
    Attach {
        requested: ProcessId,
        observe: bool,
        reply: Reply<StopId>,
    },
    LaunchByExec {
        requested: ProcessId,
        stop_at_entry: bool,
        release: Box<dyn FnOnce() + Send>,
        reply: Reply<ExecutionId>,
    },

    Adopt {
        pid: Pid,

        launched: bool,
        reply: Reply<StopId>,
    },

    AdoptExec {
        pid: Pid,
        launched: bool,
        reply: Reply<ExecutionId>,
    },
}

#[cfg(debug_assertions)]
const PANIC_AFTER: &str = "MICROSCOPE_TEST_PANIC_AFTER";

#[cfg(debug_assertions)]
const WAITER_PANIC_AFTER: &str = "MICROSCOPE_TEST_WAITER_PANIC_AFTER";

pub fn spawn_controller(
    executable: Executable,
    debug_info: DebugInfo,
    channels: ControllerChannels,
) -> Result<(watch::Receiver<Arc<ModuleImage>>, ControllerJoin)> {
    let program = watch::Sender::new(Arc::clone(&debug_info.image));
    let current = program.subscribe();

    let hosting = tracer::Tracer::alone(Box::new(move |host| {
        Box::new(hosted_controller(
            host, executable, debug_info, channels, program,
        ))
    }))?;

    Ok((current, ControllerJoin::Hosted(hosting)))
}

pub(super) type HostedEdge = LinuxPtrace;

fn hosted_controller(
    host: &tracer::HostContext<'_>,
    executable: Executable,
    debug_info: DebugInfo,
    channels: ControllerChannels,
    program: watch::Sender<Arc<ModuleImage>>,
) -> Controller<LinuxPtrace> {
    record!("started for {}", executable.display_path.display());
    let membership = host.membership(channels.sender.clone());
    let ptrace = LinuxPtrace::hosted(membership);
    Controller::new(
        SessionLease::detached(),
        executable,
        debug_info,
        channels,
        program,
        ptrace,
    )
}

pub struct GroupBackend {
    tracer: Option<tracer::Tracer>,
    thread: Option<JoinHandle<()>>,

    pub notices: tokio::sync::mpsc::UnboundedReceiver<follow::GroupNotice>,
}

impl GroupBackend {
    pub fn join(mut self) -> std::result::Result<(), ()> {
        drop(self.tracer.take());
        self.thread
            .take()
            .map_or(Ok(()), |thread| thread.join().map_err(|_| ()))
    }
}

pub fn spawn_group(
    executable: Executable,
    debug_info: DebugInfo,
    channels: ControllerChannels,
    policy: crate::FollowPolicy,
    capacity: follow::Capacity,
) -> Result<(
    watch::Receiver<Arc<ModuleImage>>,
    ControllerJoin,
    GroupBackend,
)> {
    let program = watch::Sender::new(Arc::clone(&debug_info.image));
    let current = program.subscribe();
    let follows = policy.mode != crate::FollowMode::None;
    let following = Arc::new(follow::Following::new(follow::Policy {
        policy,
        launched: Some(executable.identity.inode),
    }));
    let (notices, received) = tokio::sync::mpsc::unbounded_channel();
    let (tracer, thread) = tracer::Tracer::start(Some(follow::GroupSetup {
        following: Arc::clone(&following),
        notices,
        capacity,
        debug_files: executable.debug_files.clone(),
    }))?;

    let ended = tracer.host(Box::new(move |host| {
        let mut controller = hosted_controller(host, executable, debug_info, channels, program);
        if follows {
            follow::join_group(
                &mut controller,
                follow::Membership {
                    following,
                    root: true,
                    parent: None,
                    settings_taken: 0,
                },
            );
        }
        Box::new(controller)
    }))?;

    Ok((
        current,
        ControllerJoin::Hosted(tracer::Hosting::member(ended)),
        GroupBackend {
            tracer: Some(tracer),
            thread: Some(thread),
            notices: received,
        },
    ))
}

pub enum ControllerJoin {
    Thread(JoinHandle<()>),

    Hosted(tracer::Hosting),
}

impl ControllerJoin {
    pub fn join(self) -> std::result::Result<(), ()> {
        match self {
            Self::Thread(thread) => thread.join().map_err(|_| ()),
            Self::Hosted(hosting) => hosting.join(),
        }
    }
}

impl<P: LinuxTraceOps> tracer::Hosted for Controller<P> {
    fn next_message(&self) -> Option<ControllerMessage> {
        Self::next_message(self, false)
    }

    fn handle_message(&mut self, message: ControllerMessage) -> bool {
        Self::handle_message(self, message)
    }

    fn poll_queue(&self, context: &mut std::task::Context<'_>) -> bool {
        match self.inbox.messages.borrow_mut().poll_recv(context) {
            std::task::Poll::Ready(Some(message)) => {
                self.inbox.pending.borrow_mut().push_back(message);
                true
            }
            std::task::Poll::Ready(None) | std::task::Poll::Pending => false,
        }
    }

    fn deadline(&self) -> Option<std::time::Instant> {
        self.agent_deadline()
    }

    fn release_after_panic(&mut self) {
        panic_release::release_after_panic(self);
    }
}

impl<P: InspectionOps> Controller<P> {
    pub fn new(
        lease: SessionLease,
        executable: Executable,
        debug_info: DebugInfo,
        channels: ControllerChannels,
        program: watch::Sender<Arc<ModuleImage>>,
        ptrace: P,
    ) -> Self {
        let DebugInfo {
            image: module_image,
            unwind: unwind_info,
            variables: variable_info,
        } = debug_info;
        let main = RuntimeModule {
            loaded: LoadedModule::main(module_image.id(), crate::LoadBias::default()),
            image: Arc::clone(&module_image),
            unwind: Arc::clone(&unwind_info),
            variables: Arc::clone(&variable_info),
            tls: None,
        };
        let launched = MainProgram {
            id: main.loaded.id,
            variables: variable_info,
            executable: executable.display_path,
            identity: executable.identity,
            c_library: executable.c_library,
            image: module_image,
            unwind: unwind_info,
        };

        Self {
            _lease: lease,
            modules: sub_engines::ModuleRegistry::new(
                launched,
                main,
                program,
                executable.launch_path,
                executable.process_start_time,
                executable.debug_files,
                executable.kept,
            ),
            traps: sub_engines::TrapManager::new(),
            steps: sub_engines::StepEngine::default(),
            runtimes: sub_engines::RuntimeCoordinator::default(),
            inbox: MessageInbox {
                messages: RefCell::new(channels.receiver),
                pending: RefCell::new(VecDeque::new()),
            },
            alarm: RefCell::new(None),
            views: presentation::Views::default(),
            message_sender: channels.sender,
            events: channels.events,
            ptrace,
            session: Session::idle(),
            shutdown: None,
            ending: Ending::Kill,
            group: None,
            revision: 0,
            messages_served: 0,

            #[cfg(debug_assertions)]
            panic_after: std::env::var(PANIC_AFTER).ok(),

            #[cfg(debug_assertions)]
            waiter_panic_after: std::env::var(WAITER_PANIC_AFTER).ok(),
        }
    }
}

impl<P: InspectionOps> Controller<P> {
    pub(crate) fn process_view<'a>(
        &'a self,
        inferior: &'a Inferior,
    ) -> crate::inspect::ProcessView<'a> {
        crate::inspect::ProcessView {
            tgid: inferior.tgid,
            loaded_module: inferior.loaded_module,
            unfollowed_exec: inferior.unfollowed_exec.as_deref(),
            stop: inferior.run.stop(),
            threads: &inferior.threads,
            breakpoints: &inferior.traps.breakpoints,
            user_breakpoints: &self.traps.breakpoints,
            holdings: &inferior.runtimes.holdings,
            inspectors: Some(&inferior.runtimes.inspectors),
            entered_new_task: new_task::entered_new_task(self),
        }
    }

    pub(crate) fn target_view(&self) -> crate::inspect::TargetView<'_, P> {
        let process = self
            .session
            .inferior()
            .map(|inferior| self.process_view(inferior));
        crate::inspect::TargetView {
            ptrace: &self.ptrace,
            main: &self.modules.main,
            modules: &self.modules.loaded,
            code_copies: &self.modules.code_copies,
            views: &self.views,
            runtime_models: &self.runtimes.models,
            signals: &self.traps.signals,
            revision: self.revision,
            process,
            interrupt: &self.inbox,
        }
    }

    pub(super) fn runs_step(&self, owner: StepOwner, pid: Pid) -> bool {
        let Some(task) = owner.task else {
            return owner.thread == pid;
        };

        let view = self.target_view();
        view.process.as_ref().is_some_and(|process| {
            crate::inspect::runtimes::current_task(&view, process, pid)
                .is_some_and(|current| current == Ok(Some(task)))
        })
    }

    pub(super) fn select_frame(
        &mut self,
        stop_id: StopId,
        context: ExecutionContext,
        frame: StackFrameId,
    ) -> Result<crate::StackFrame> {
        let selected = crate::inspect::frames::resolve_select_frame(
            &self.target_view(),
            stop_id,
            context,
            frame,
        )?;
        let inferior = self.session.inferior_mut().ok_or(Error::NotRunning)?;
        inferior
            .run
            .stop_mut()
            .ok_or(Error::NotStopped)?
            .selected_frames
            .insert(context, frame);
        self.bump_revision();
        Ok(selected)
    }

    pub(super) fn select_context(
        &mut self,
        stop_id: StopId,
        context: ExecutionContext,
    ) -> Result<()> {
        let (thread, presentation) =
            crate::inspect::frames::resolve_select_context(&self.target_view(), stop_id, context)?;
        let inferior = self.session.inferior_mut().ok_or(Error::NotRunning)?;
        let stop = inferior.run.stop_mut().ok_or(Error::NotStopped)?;
        if let (Some(pid), Some(presentation)) = (thread, presentation) {
            stop.presentations.insert(pid, presentation);
        }
        stop.selected = context;
        stop.selected_thread = thread;
        self.bump_revision();
        Ok(())
    }

    fn drain_messages(&self) {
        self.inbox.drain();
    }

    pub fn next_message(&self, block: bool) -> Option<ControllerMessage> {
        self.drain_messages();
        let deadline = self.agent_deadline();
        if deadline.is_some_and(|deadline| deadline <= std::time::Instant::now()) {
            return Some(ControllerMessage::AgentTimeout);
        }

        if deadline.is_some() {
            crate::count!("agent_outstanding_messages", 1);
        }

        let mut pending = self.inbox.pending.borrow_mut();
        if let Some(preempting) = pending
            .iter()
            .position(ControllerMessage::preempts_inspection)
        {
            let index = pending
                .iter()
                .take(preempting + 1)
                .position(|message| !message.reads_one_stop())
                .unwrap_or(preempting);
            return pending.remove(index);
        }

        if let Some(message) = pending.pop_front() {
            return Some(message);
        }

        drop(pending);
        if !block {
            return None;
        }

        if let Some(deadline) = deadline
            && !self.set_alarm(deadline)
        {
            return self.poll_messages();
        }

        self.inbox.messages.borrow_mut().blocking_recv()
    }

    fn agent_deadline(&self) -> Option<std::time::Instant> {
        self.session.inferior().and_then(|inferior| {
            inferior
                .runtimes
                .agents
                .values()
                .filter_map(runtime_agents::Installation::deadline)
                .chain(inferior.runtimes.inspectors.interrupt)
                .chain(inferior.runtimes.inspectors.assignment_deadline())
                .chain(
                    inferior
                        .runtimes
                        .inspectors
                        .cleanup
                        .as_ref()
                        .and_then(inspector::teardown::Cleanup::deadline),
                )
                .min()
        })
    }

    fn set_alarm(&self, deadline: std::time::Instant) -> bool {
        let mut alarm = self.alarm.borrow_mut();
        if alarm.is_none() {
            let sender = self.message_sender.clone();
            match alarm::AlarmThread::spawn(move || {
                let _ = sender.try_send(ControllerMessage::AgentTimeout);
            }) {
                Ok(started) => *alarm = Some(started),
                #[cfg_attr(
                    not(debug_assertions),
                    expect(unused_variables, reason = "only recorded")
                )]
                Err(error) => {
                    record!("the alarm did not start: {error}");
                    return false;
                }
            }
        }

        alarm.as_ref().is_some_and(|alarm| {
            alarm.set(deadline);
            true
        })
    }

    fn poll_messages(&self) -> Option<ControllerMessage> {
        loop {
            let Some(deadline) = self.agent_deadline() else {
                return self.inbox.messages.borrow_mut().blocking_recv();
            };
            let now = std::time::Instant::now();
            if now >= deadline {
                return Some(ControllerMessage::AgentTimeout);
            }
            match self.inbox.messages.borrow_mut().try_recv() {
                Ok(message) => return Some(message),
                Err(mpsc::error::TryRecvError::Disconnected) => return None,
                Err(mpsc::error::TryRecvError::Empty) => {}
            }
            crate::count!("agent_poll_sleeps", 1);
            thread::sleep((deadline - now).min(std::time::Duration::from_millis(5)));
        }
    }

    fn join_waiter(&self, waiter: Waiter) -> Result<()> {
        waiter.stop_and_join(|| self.drain_messages())
    }

    fn serve_later(&self, request: Request) {
        record!("interrupted {}", request.describe());
        self.inbox
            .pending
            .borrow_mut()
            .push_front(ControllerMessage::Request(request));
    }
}

#[cfg(test)]
mod tests;
