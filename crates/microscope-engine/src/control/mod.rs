//! OS-neutral debugger controller and sub-engines parameterized over
//! [`TargetRead`] and [`LiveTraceOps`].
//!
//! Runs identically against Linux `ptrace`, macOS Mach exceptions, post-mortem
//! core dumps, and deterministic `FakeTrace` model tests.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread;

use tokio::sync::{mpsc, watch};

pub use crate::arch::Registers;
pub(crate) use crate::arch::debug_registers;
pub use crate::arch::x86_64::BREAKPOINT_OPCODE;
use crate::backend::{ControllerChannels, ControllerMessage, EventSender, Executable};
use crate::debug_info::DebugInfo;
pub(crate) use crate::group::following as follow;
pub(crate) use crate::inspect::activation;
pub(crate) use crate::inspect::async_frames;
pub(crate) use crate::inspect::frames;
pub(crate) use crate::inspect::holdings;
pub(crate) use crate::inspect::presentation;
pub(crate) use crate::inspect::runtimes;
pub(crate) use crate::inspect::{PublicStop, StopCaches, selected_frame};
use crate::protocol::{ExceptionInfo, ExecutionId, ProcessId, Reply, Request, StopId};
pub(crate) use crate::target::events::{
    PendingSignal, SignalMetadata, TRAP_HARDWARE_BREAKPOINT, TRAP_UNKNOWN, WaitEvent,
};
pub(crate) use crate::target::signals::{self, Signal};
pub(crate) use crate::target::tls;
use crate::target::traits::{LiveTraceOps, TargetRead, Waiter};
use crate::{Error, ExecutionContext, LoadedModule, ModuleImage, Result, StackFrameId, ThreadId};

mod alarm;
mod assignments;
mod awaits;
pub(crate) mod breakpoints;
mod catchpoints;
mod cdp;
pub(crate) mod classify;
pub(crate) mod code_copies;
mod dispatch;
mod eval_call;
mod evaluation;
mod exceptions;
mod indirect;
pub(crate) mod inspector;
pub(crate) mod internal_stops;
mod interpreted_watches;
mod invariants;
mod jit_objects;
mod language_exceptions;
pub(crate) mod libraries;
pub(crate) mod lifecycle;
mod loops;
mod managed;
pub(crate) mod memory;
pub(crate) mod modules;
mod new_task;
pub(crate) mod node_launch;
pub(crate) mod panic_release;
pub(crate) mod python_launch;
mod returns;
pub(crate) mod run_control;
pub(crate) mod run_phase;
pub(crate) mod runtime_agents;
mod runtime_steps;
pub(crate) mod session;
mod stack_watches;
mod step_targets;
mod stepping;
mod sub_engines;
pub(crate) mod trap;
mod types;
pub(crate) mod vdso;
pub(crate) mod watchpoints;
pub(crate) mod writes;

pub use inspector::InspectorMessage;
use run_phase::{RunPhase, StopBarrier};
#[cfg(test)]
pub(crate) use session::Shutdown;
#[cfg(not(test))]
use session::Shutdown;
use session::{Orphans, Session};

use classify::is_superseded;
use dispatch::{
    scoped_threads, validate_image_current, validate_process, validate_public_stop,
    validate_resumable, validate_stopped_thread,
};
pub use types::{
    ActiveExecution, BreakpointOwner, BreakpointSite, Inferior, NativeThreadState, SessionLease,
    TargetError, TraceThread, WatchRecord, WatchState,
};
#[cfg(test)]
pub(crate) use types::{
    ActiveKind, ClassifiedStop, ExpectedStop, InferiorOrigin, RawStopRecord, StepOwner, StepStart,
};
#[cfg(not(test))]
use types::{
    ActiveKind, ClassifiedStop, ExpectedStop, InferiorOrigin, RawStopRecord, StepOwner, StepStart,
};
pub(crate) use types::{Edit, MainProgram, MessageInbox, RuntimeModule, Tracked};
use types::{
    EpilogueTraversal, Resume, ResumeGuard, ReturnTraversal, Terminating, VforkWindow,
    steps_instructions,
};

pub(crate) const MAX_LOGICAL_MEMORY_READ: usize = 1024 * 1024;
pub(crate) const MAX_PUBLIC_MEMORY_READ: u64 = 64 * 1024;
pub(crate) const MAX_VALUE_CHILD_PAGE_LIMIT: u32 = 256;

static SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn backend_error(error: TargetError) -> Error {
    Error::backend(error)
}

#[inline]
pub(crate) const fn debug_thread_id(tid: ThreadId) -> ThreadId {
    tid
}

#[inline]
#[expect(
    clippy::unnecessary_wraps,
    reason = "legacy call sites still propagate Result with ?"
)]
pub(crate) const fn debug_pid(tid: ThreadId) -> Result<ThreadId> {
    Ok(tid)
}

#[inline]
pub(crate) const fn process_id(pid: ProcessId) -> ProcessId {
    pid
}

pub(crate) fn exception_info(os: crate::TargetOs, signal: Signal) -> ExceptionInfo {
    ExceptionInfo::new(signal.code(), signal.name_for(os))
}

fn pending_exception_info(os: crate::TargetOs, pending: PendingSignal) -> ExceptionInfo {
    let name = pending.signal.name_for(os);
    ExceptionInfo::new(
        pending.signal.code(),
        signals::describe_for(
            os,
            &name,
            pending.signal.number(),
            pending.code,
            pending.fault_address,
            pending.sender,
        ),
    )
}

pub struct Controller<P: TargetRead> {
    _lease: SessionLease,

    pub(crate) modules: sub_engines::ModuleRegistry,
    pub(crate) traps: sub_engines::TrapManager,
    pub(crate) steps: sub_engines::StepEngine,
    pub(crate) runtimes: sub_engines::RuntimeCoordinator,

    pub(crate) inbox: MessageInbox,
    alarm: RefCell<Option<alarm::AlarmThread>>,
    pub(crate) views: presentation::Views,
    pub(crate) message_sender: mpsc::Sender<ControllerMessage>,
    pub(crate) events: EventSender,
    pub(crate) ptrace: P,
    pub session: Session,
    pub shutdown: Option<Shutdown>,
    ending: Ending,
    pub(crate) group: Option<follow::Membership>,
    pub(crate) revision: u64,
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

pub(crate) enum Start {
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
    #[allow(dead_code)]
    Adopt {
        pid: ProcessId,
        launched: bool,
        reply: Reply<StopId>,
    },
    #[allow(dead_code)]
    AdoptExec {
        pid: ProcessId,
        launched: bool,
        reply: Reply<ExecutionId>,
    },
}

#[cfg(debug_assertions)]
const PANIC_AFTER: &str = "MICROSCOPE_TEST_PANIC_AFTER";

#[cfg(debug_assertions)]
const WAITER_PANIC_AFTER: &str = "MICROSCOPE_TEST_WAITER_PANIC_AFTER";

impl<P: TargetRead> Controller<P> {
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
            traps: sub_engines::TrapManager::for_os(ptrace.target().os),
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

    pub(crate) fn process_view<'a>(
        &'a self,
        inferior: &'a Inferior,
    ) -> crate::inspect::ProcessView<'a> {
        crate::inspect::ProcessView {
            tgid: inferior.tgid,
            main_thread: inferior.main_thread,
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

    pub(super) fn runs_step(&self, owner: StepOwner, tid: ThreadId) -> bool {
        let Some(task) = owner.task else {
            return owner.thread == tid;
        };

        let view = self.target_view();
        view.process.as_ref().is_some_and(|process| {
            crate::inspect::runtimes::current_task(&view, process, tid)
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
        if let (Some(tid), Some(presentation)) = (thread, presentation) {
            stop.presentations.insert(tid, presentation);
        }
        stop.selected = context;
        stop.selected_thread = thread;
        self.bump_revision();
        Ok(())
    }

    pub(crate) fn drain_messages(&self) {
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

    pub(crate) fn agent_deadline(&self) -> Option<std::time::Instant> {
        self.session.inferior().and_then(|inferior| {
            inferior
                .runtimes
                .agents
                .values()
                .filter_map(runtime_agents::Installation::deadline)
                .chain(inferior.runtimes.agent_pause)
                .chain(inferior.runtimes.inspectors.interrupt)
                .chain(inferior.runtimes.inspectors.assignment_deadline())
                .chain(
                    inferior
                        .run
                        .execution()
                        .and_then(|_| inferior.runtimes.inspectors.open_deadline()),
                )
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

    #[allow(dead_code)]
    pub(crate) fn poll_queue(&self, context: &mut std::task::Context<'_>) -> bool {
        match self.inbox.messages.borrow_mut().poll_recv(context) {
            std::task::Poll::Ready(Some(message)) => {
                self.inbox.pending.borrow_mut().push_back(message);
                true
            }
            std::task::Poll::Ready(None) | std::task::Poll::Pending => false,
        }
    }
}

impl<P: LiveTraceOps> Controller<P> {
    pub(crate) fn release_after_panic(&mut self) {
        panic_release::release_after_panic(self);
    }
}
