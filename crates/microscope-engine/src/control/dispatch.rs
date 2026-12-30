use super::classify::{is_stopping_signal_for, is_superseded};
use super::session::{Session, Shutdown};
use super::signals::Signal;
use crate::ThreadId as Pid;
use crate::backend::ControllerMessage;
use crate::protocol::{
    ConfigRequest, ControlRequest, DebuggerEvent, ExceptionStops, ExitStatus, InferiorState,
    InspectRequest, ProcessId, Request, ResumeScope, SessionConfigSink, SignalPolicy,
    StateSnapshot, StopId, StopReason, ThreadSnapshot, ThreadState as ObservableThreadState,
};
use crate::target::events::WaitEvent;
use crate::target::traits::{LiveTraceOps, TargetRead, is_vanished_tracee};
use crate::{Error, Result};
use std::collections::BTreeSet;
use std::sync::Arc;

#[cfg(debug_assertions)]
use super::PANIC_AFTER;
use super::{
    ClassifiedStop, Controller, Edit, Ending, ExpectedStop, Inferior, NativeThreadState, Start,
    TargetError, assignments, awaits, backend_error, breakpoints, catchpoints, classify, debug_pid,
    debug_thread_id, evaluation, exception_info, follow, inspector, internal_stops, invariants,
    lifecycle, process_id, run_control, runtime_agents, session, watchpoints, writes,
};

impl<P: LiveTraceOps> Controller<P> {
    pub fn handle_message(&mut self, message: ControllerMessage) -> bool {
        follow::take_group_settings(self);
        let keeps_running = match message {
            ControllerMessage::Request(request) => {
                record!("request {}", request.describe());
                let _span = crate::span!("request", "{}", request.describe());

                #[cfg(debug_assertions)]
                let injected = self
                    .panic_after
                    .as_ref()
                    .is_some_and(|prefix| request.describe().starts_with(prefix.as_str()));
                #[cfg(debug_assertions)]
                let waiter_injected = self
                    .waiter_panic_after
                    .as_ref()
                    .is_some_and(|prefix| request.describe().starts_with(prefix.as_str()));
                let keeps_running = self.handle_request(request);

                #[cfg(debug_assertions)]
                if waiter_injected {
                    self.ptrace.inject_waiter_panic();
                }

                #[cfg(debug_assertions)]
                assert!(!injected, "a panic injected by {PANIC_AFTER}");
                keeps_running
            }
            ControllerMessage::AgentTimeout => {
                let now = std::time::Instant::now();
                if let Err(error) = runtime_agents::agent_timeout(self, now)
                    .and_then(|()| runtime_agents::agent_pause_expired(self, now))
                    .and_then(|()| inspector::pauses::interrupt_expired(self, now))
                    .and_then(|()| inspector::assignments::assignment_expired(self, now))
                    .and_then(|()| inspector::inspector_open_timeout(self, now))
                    .and_then(|()| inspector::teardown::inspector_cleanup_timeout(self, now))
                {
                    lifecycle::fail_inferior(self, error);
                }
                true
            }
            ControllerMessage::Inspector(message) => {
                if let Err(error) = inspector::inspector_message(self, message) {
                    lifecycle::fail_inferior(self, error);
                }
                true
            }
            ControllerMessage::Wait(status) => {
                let _span = crate::span!("wait");
                self.handle_wait(status)
            }
        };

        if cfg!(debug_assertions) {
            self.messages_served += 1;
            if self
                .messages_served
                .is_multiple_of(invariants::invariant_check_stride(self))
            {
                invariants::check_invariants(self);
            }
        }

        let keeps_running = keeps_running && !(self.shutdown.is_some() && self.session.is_idle());
        if !keeps_running {
            self.answer_queued_shutdowns();
        }
        keeps_running
    }

    fn answer_queued_shutdowns(&self) {
        self.inbox.messages.borrow_mut().close();
        self.drain_messages();
        for message in self.inbox.pending.borrow_mut().drain(..) {
            if let ControllerMessage::Request(Request::Shutdown { reply }) = message {
                let _ = reply.send(Ok(()));
            }
        }
    }

    pub(super) fn handle_request(&mut self, request: Request) -> bool {
        match request {
            Request::Shutdown { reply } => {
                let idle = self.session.is_idle();
                match &mut self.shutdown {
                    None => lifecycle::begin_shutdown(self, Some(reply)),
                    Some(_) if idle => {
                        let _ = reply.send(Ok(()));
                    }

                    Some(Shutdown {
                        reply: waiting @ None,
                    }) => *waiting = Some(reply),
                    Some(_) => {
                        let _ = reply.send(Err(Error::RequestCancelled));
                    }
                }

                return !self.session.is_idle();
            }
            Request::Snapshot { reply } => {
                let _ = reply.send(Ok(self.snapshot()));
            }
            Request::Control(control) => self.handle_control_request(control),
            Request::SessionConfig(config) => self.handle_live_config_request(config),
            Request::Inspect(InspectRequest::Evaluate {
                expression,
                mode: crate::EvaluationMode::Assign,
                limits,
                stop_id,
                context,
                frame,
                reply,
            }) => {
                let result =
                    crate::inspect::runtimes::stack_root(&self.target_view(), stop_id, context)
                        .and_then(|root| {
                            evaluation::evaluate_assigning(
                                self,
                                stop_id,
                                &root,
                                frame,
                                &expression,
                                limits,
                            )
                        });
                match result {
                    Ok(evaluation::Assigning::Made(evaluation, moved)) => {
                        let _ = reply.send(Ok(*evaluation));
                        if let Some(moved) = moved {
                            let _ = self.events.send(moved);
                        }
                    }

                    Ok(evaluation::Assigning::Running) => {
                        assignments::await_assignment(self, reply);
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
            }
            Request::Inspect(inspect) => self.handle_inspect_request(inspect),
        }

        true
    }

    fn handle_live_config_request(&mut self, config: ConfigRequest) {
        match config {
            ConfigRequest::SetExceptionStops { stops, reply } => {
                follow::share(self, follow::Setting::ExceptionStops(stops.clone()));
                internal_stops::edit(self, Edit::SetExceptionStops { stops, reply });
            }
            ConfigRequest::SetExecStops { stops, reply } => {
                follow::share(self, follow::Setting::ExecStops(stops));
                let _ = reply.send(Ok(std::mem::replace(&mut self.traps.exec_stops, stops)));
            }
            config => self.handle_shared_config_request(config),
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "the exhaustive control dispatcher keeps live protocol routing in one place"
    )]
    fn handle_control_request(&mut self, request: ControlRequest) {
        macro_rules! dispatch_control {
            (
                $req:expr;
                edit {
                    $( $edit_var:ident { $( $ef:ident ),* $(,)? } ),* $(,)?
                }
                reply {
                    $( $rep_var:ident { $( $rf:ident ),* $(,)? } => $rep_expr:expr ),* $(,)?
                }
                custom {
                    $( $pat:pat => $body:expr $(,)? )*
                }
            ) => {
                match $req {
                    $(
                        ControlRequest::$edit_var { $( $ef, )* reply } => {
                            internal_stops::edit(self, Edit::$edit_var { $( $ef, )* reply });
                        }
                    )*
                    $(
                        ControlRequest::$rep_var { $( $rf, )* reply } => {
                            let _ = reply.send($rep_expr);
                        }
                    )*
                    $(
                        $pat => $body,
                    )*
                }
            };
        }

        dispatch_control! {
            request;
            edit {
                AddBreakpoint { spec, options },
                SetBreakpointEnabled { id, enabled },
                RemoveBreakpoint { id },
                RemoveAllBreakpoints {},
                AddWatchpoint { spec, access, options },
                SetWatchpointEnabled { id, enabled },
                RemoveWatchpoint { id },
                RemoveAllWatchpoints {},
                RemoveCatchpoint { id },
            }
            reply {
                SetBreakpointCondition { id, condition } =>
                    breakpoints::set_breakpoint_condition(self, id, condition),
                SetBreakpointHitCondition { id, hit_condition } =>
                    breakpoints::set_breakpoint_hit_condition(self, id, hit_condition),
                SetBreakpointLogMessage { id, log_message } =>
                    breakpoints::set_breakpoint_log_message(self, id, log_message),
                ResolveWatchTarget { expression, stop_id, context, frame } =>
                    crate::inspect::runtimes::context_thread(&self.target_view(), stop_id, context)
                        .and_then(|pid| {
                            evaluation::resolve_watch_target(self, stop_id, pid, frame, &expression)
                        }),
                SetWatchpointCondition { id, condition } =>
                    watchpoints::set_watchpoint_condition(self, id, condition),
                SetWatchpointHitCondition { id, hit_condition } =>
                    watchpoints::set_watchpoint_hit_condition(self, id, hit_condition),
                Pause { process_id } => run_control::begin_pause(self, process_id),
                WriteMemory { process_id, stop_id, address, bytes } =>
                    writes::write_memory(self, process_id, stop_id, address, &bytes),
                Terminate {} => lifecycle::terminate(self),
            }
            custom {
                ControlRequest::ReleaseOnShutdown { reply } => {
                    self.ending = Ending::Release;
                    let _ = reply.send(Ok(()));
                }
                ControlRequest::AddCatchpoint { calls, phase, condition, reply } => {
                    let caps = crate::target::capability::PlatformCapabilities::for_os(
                        self.ptrace.target().os,
                    );
                    if let Some(reason) = caps.syscall_catchpoints.unsupported_reason() {
                        let _ = reply.send(Err(crate::Error::UnsupportedCapability(reason)));
                    } else {
                        internal_stops::edit(
                            self,
                            Edit::AddCatchpoint {
                                id: None,
                                calls,
                                phase,
                                condition,
                                reply,
                            },
                        );
                    }
                }
                ControlRequest::Launch { options, reply } => {
                    lifecycle::start(self, Start::Launch(*options, reply));
                }
                ControlRequest::Attach { process_id, observe, reply } => lifecycle::start(
                    self,
                    Start::Attach {
                        requested: process_id,
                        observe,
                        reply,
                    },
                ),
                ControlRequest::LaunchByExec { process_id, stop_at_entry, release, reply } => {
                    lifecycle::start(
                        self,
                        Start::LaunchByExec {
                            requested: process_id,
                            stop_at_entry,
                            release,
                            reply,
                        },
                    );
                }
                ControlRequest::Continue { process_id, stop_id, scope, exception, reply } => {
                    run_control::resume(self, process_id, stop_id, scope, exception, reply);
                }
                ControlRequest::Step {
                    process_id,
                    stop_id,
                    context,
                    frame,
                    kind,
                    call,
                    scope,
                    exception,
                    reply,
                } => match crate::inspect::runtimes::context_thread(
                    &self.target_view(),
                    stop_id,
                    context,
                ) {
                    Ok(pid) => run_control::step(
                        self,
                        process_id,
                        stop_id,
                        pid,
                        frame,
                        (kind, call),
                        scope,
                        exception,
                        reply,
                    ),
                    Err(Error::TaskParked(task)) if call.is_none() => {
                        let result = awaits::step_suspended(
                            self,
                            (process_id, stop_id),
                            task,
                            frame,
                            kind,
                            scope,
                            exception,
                        );
                        run_control::reply_execution(self, result, scope, reply);
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                },
                ControlRequest::Advance {
                    process_id,
                    stop_id,
                    context,
                    frame,
                    spec,
                    scope,
                    exception,
                    reply,
                } => match crate::inspect::runtimes::context_thread(
                    &self.target_view(),
                    stop_id,
                    context,
                ) {
                    Ok(pid) => run_control::advance(
                        self, process_id, stop_id, pid, frame, spec, scope, exception, reply,
                    ),
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                },
                ControlRequest::Jump { process_id, stop_id, context, spec, reply } => {
                    match crate::inspect::runtimes::context_thread(
                        &self.target_view(),
                        stop_id,
                        context,
                    ) {
                        Ok(pid) => writes::jump(self, process_id, stop_id, pid, spec, reply),
                        Err(error) => {
                            let _ = reply.send(Err(error));
                        }
                    }
                }
                ControlRequest::EvaluateCall { stop_id, context, frame, expression, reply } => {
                    super::eval_call::begin_eval_call(
                        self, stop_id, context, frame, expression, reply,
                    );
                }
                ControlRequest::Kill { reply } => lifecycle::kill(self, reply),
            }
        }
    }
}

impl<P: TargetRead> SessionConfigSink for Controller<P> {
    fn target_os(&self) -> crate::TargetOs {
        self.ptrace.target().os
    }

    fn views_mut(&mut self) -> &mut crate::inspect::presentation::Views {
        &mut self.views
    }

    fn step_runtime_mut(&mut self) -> &mut crate::StepRuntime {
        &mut self.steps.runtime
    }

    fn step_skips_mut(&mut self) -> &mut crate::StepSkips {
        &mut self.steps.step_skips
    }

    fn signals_mut(&mut self) -> &mut crate::target::signals::SignalPolicies {
        &mut self.traps.signals
    }

    fn exception_stops_mut(&mut self) -> &mut ExceptionStops {
        &mut self.runtimes.exception_stops
    }

    fn exec_stops_mut(&mut self) -> &mut bool {
        &mut self.traps.exec_stops
    }

    fn select_context(&mut self, stop_id: StopId, context: crate::ExecutionContext) -> Result<()> {
        Self::select_context(self, stop_id, context)
    }

    fn select_frame(
        &mut self,
        stop_id: StopId,
        context: crate::ExecutionContext,
        frame: crate::StackFrameId,
    ) -> Result<crate::StackFrame> {
        Self::select_frame(self, stop_id, context, frame)
    }

    fn on_views_updated(&mut self, views: &Arc<crate::view::ViewSet>) {
        follow::share(self, follow::Setting::Views(Arc::clone(views)));
    }

    fn on_views_enabled(&mut self, enabled: bool) {
        follow::share(self, follow::Setting::ViewsEnabled(enabled));
    }

    fn on_step_runtime(&mut self, runtime: crate::StepRuntime) {
        follow::share(self, follow::Setting::StepRuntime(runtime));
    }

    fn on_step_skips(&mut self, skips: &crate::StepSkips) {
        follow::share(self, follow::Setting::StepSkips(skips.clone()));
    }

    fn on_signal_policy(&mut self, signal: Signal, policy: SignalPolicy) {
        follow::share(self, follow::Setting::Signal(signal, policy));
    }
}

impl<P: TargetRead> Controller<P> {
    fn handle_shared_config_request(&mut self, config: ConfigRequest) {
        config.apply(self);
    }

    fn handle_inspect_request(&self, request: InspectRequest) {
        if let Some(deferred) = self.target_view().handle_inspect_request(request) {
            self.serve_later(Request::Inspect(deferred));
        }
    }
}

impl<P: LiveTraceOps> Controller<P> {
    pub(crate) fn handle_wait(&mut self, status: WaitEvent) -> bool {
        if matches!(self.session, Session::Draining { .. }) {
            return lifecycle::handle_orphan_wait(self, status);
        }

        if self.shutdown.is_some() && !inspector::teardown::inspector_cleanup_running(self) {
            return lifecycle::handle_shutdown_wait(self, status);
        }

        let reported = (!matches!(
            status,
            WaitEvent::Exited(..) | WaitEvent::Signaled(..) | WaitEvent::Continued(_)
        ))
        .then(|| status.pid());

        if let Err(error) = self.process_wait(status)
            && !(is_vanished_tracee(&error)
                && (self.release_superseded_threads(reported) || self.every_thread_exiting()))
        {
            lifecycle::fail_inferior(self, error);
        }

        true
    }

    pub(super) fn lost_to_sigkill(&self, error: &Error) -> bool {
        is_vanished_tracee(error)
            && self.session.inferior().is_some_and(|inferior| {
                inferior.threads.iter().any(|(&pid, thread)| {
                    matches!(thread.state, NativeThreadState::Stopped)
                        && is_superseded(&self.ptrace.signal_metadata(pid))
                })
            })
    }

    fn every_thread_exiting(&self) -> bool {
        self.session.inferior().is_some_and(|inferior| {
            inferior
                .threads
                .values()
                .all(|thread| matches!(thread.state, NativeThreadState::Exiting))
        })
    }

    pub(super) fn release_superseded_threads(&mut self, handled: Option<Pid>) -> bool {
        let Some(inferior) = self.session.inferior_mut() else {
            return false;
        };

        let mut found = false;
        for (&pid, thread) in &mut inferior.threads {
            if (matches!(thread.state, NativeThreadState::Stopped) || handled == Some(pid))
                && is_superseded(&self.ptrace.signal_metadata(pid))
            {
                record!("{pid} left its stop while it was handled");
                thread.state = NativeThreadState::Running;
                found = true;
            }
        }

        found
    }

    pub(crate) fn process_wait(&mut self, status: WaitEvent) -> Result<()> {
        let pid = status.pid();
        let inferior = self.session.inferior().ok_or(Error::NotRunning)?;
        if !inferior.threads.contains_key(&pid) {
            if matches!(
                status,
                WaitEvent::PtraceEvent(_, _, crate::target::events::EVENT_EXEC)
            ) {
                return lifecycle::handle_exec_event(self, pid);
            }
            if lifecycle::absorb_untracked_wait(self, &status) {
                return Ok(());
            }

            return Err(backend_error(TargetError::UnexpectedWait(format!(
                "unowned {status:?}"
            ))));
        }

        if matches!(inferior.thread(pid)?.expected, ExpectedStop::AdoptedExec) {
            match status {
                WaitEvent::Stopped(pid, signal) => {
                    return self.ptrace.continue_execution(pid, Some(signal));
                }
                WaitEvent::PtraceEvent(pid, _, crate::target::events::EVENT_STOP) => {
                    return self.ptrace.continue_execution(pid, None);
                }
                _ => {}
            }
        }

        match status {
            WaitEvent::Exited(pid, code) => {
                lifecycle::handle_terminal(self, pid, ExitStatus::Code(i64::from(code)))
            }
            WaitEvent::Signaled(pid, signal, _) => {
                let os = self.ptrace.target().os;
                lifecycle::handle_terminal(
                    self,
                    pid,
                    ExitStatus::Terminated(exception_info(os, signal)),
                )
            }
            WaitEvent::PtraceEvent(pid, signal, crate::target::events::EVENT_STOP) => {
                self.handle_event_stop(pid, signal)
            }
            WaitEvent::PtraceEvent(pid, _, event) => {
                lifecycle::handle_ptrace_event(self, pid, event)
            }
            WaitEvent::PtraceSyscall(pid) => catchpoints::handle_syscall_stop(self, pid),
            WaitEvent::Stopped(pid, signal) => {
                let initial = self
                    .session
                    .inferior()
                    .and_then(|inferior| inferior.threads.get(&pid))
                    .is_some_and(|thread| matches!(thread.expected, ExpectedStop::InitialExec));
                if initial && signal == Signal::SIGTRAP {
                    lifecycle::handle_initial_stop(self, pid)
                } else {
                    let stop = classify::classify_stop(self, pid, signal);
                    run_control::handle_classified_stop(self, pid, stop)
                }
            }
            other @ (WaitEvent::Continued(_) | WaitEvent::ThreadDiscovered(_)) => Err(
                backend_error(TargetError::UnexpectedWait(format!("{other:?}"))),
            ),
        }
    }

    fn handle_event_stop(&mut self, pid: Pid, signal: Signal) -> Result<()> {
        if is_superseded(&self.ptrace.signal_metadata(pid)) {
            return run_control::handle_classified_stop(self, pid, ClassifiedStop::Superseded);
        }

        let thread = self
            .session
            .inferior()
            .ok_or(Error::NotRunning)?
            .thread(pid)?;
        if matches!(thread.expected, ExpectedStop::InitialAttach) {
            return lifecycle::handle_initial_attach_stop(self, pid);
        }

        let stop = if matches!(thread.state, NativeThreadState::Starting)
            && matches!(thread.expected, ExpectedStop::None)
        {
            ClassifiedStop::ThreadStart
        } else if thread.debugger_stop_pending {
            ClassifiedStop::DebuggerRequested
        } else if is_stopping_signal_for(self.ptrace.target().os, signal) {
            ClassifiedStop::GroupStop(signal)
        } else if signal == Signal::SIGTRAP {
            ClassifiedStop::DebuggerRequested
        } else {
            return lifecycle::handle_ptrace_event(self, pid, crate::target::events::EVENT_STOP);
        };

        run_control::handle_classified_stop(self, pid, stop)
    }
}

impl<P: TargetRead> Controller<P> {
    pub(crate) fn snapshot(&self) -> StateSnapshot {
        let Some(inferior) = self.session.inferior() else {
            return StateSnapshot {
                revision: self.revision,
                inferior: self
                    .session
                    .ended()
                    .map_or(InferiorState::NotStarted, session::Ended::state),
                stop_id: None,
                selected: None,
                selected_frame: None,
                threads: Arc::from([]),
                presentation: None,
                breakpoints: breakpoints::breakpoint_snapshot(self),
                watchpoints: Arc::from([]),
                catchpoints: self.traps.catchpoints.values().cloned().collect(),
            };
        };

        let process_id = process_id(inferior.tgid);
        let state = inferior.run.stop().map_or_else(
            || InferiorState::Running {
                process_id,
                execution_id: inferior.run.execution().map(|active| active.id),
            },
            |stop| InferiorState::Stopped {
                process_id,
                stop_id: stop.id,
                thread_id: debug_thread_id(stop.triggering_thread),
                reason: stop.reason.clone(),
            },
        );
        let view = self.target_view();
        let process = view.process.as_ref();
        let threads = inferior
            .threads
            .iter()
            .filter(|&(&pid, thread)| !inferior.exited_leader(pid, thread))
            .map(|(&pid, thread)| {
                let id = debug_thread_id(pid);
                if matches!(thread.state, NativeThreadState::Stopped) {
                    ThreadSnapshot::stopped(
                        &view,
                        process,
                        id,
                        thread.name.clone(),
                        thread.reason.clone(),
                    )
                } else {
                    ThreadSnapshot {
                        id,
                        name: thread.name.clone(),
                        activity: None,
                        labels: Arc::from([]),
                        state: ObservableThreadState::Running,
                    }
                }
            })
            .collect::<Vec<_>>()
            .into();

        StateSnapshot::from_stop(
            self.revision,
            state,
            inferior.run.stop(),
            threads,
            breakpoints::breakpoint_snapshot(self),
            inferior
                .traps
                .watch
                .watchpoints
                .values()
                .map(|record| record.watchpoint.clone())
                .collect::<Vec<_>>()
                .into(),
            self.traps.catchpoints.values().cloned().collect(),
        )
    }
}

impl<P: TargetRead> Controller<P> {
    pub(super) fn bump_revision(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        let _ = self.events.send(DebuggerEvent::StateChanged {
            revision: self.revision,
        });
    }
}

pub(super) fn validate_process(inferior: &Inferior, requested: ProcessId) -> Result<()> {
    if process_id(inferior.tgid) == requested {
        Ok(())
    } else {
        Err(Error::NotRunning)
    }
}

pub(super) fn validate_public_stop(inferior: &Inferior, requested: Option<StopId>) -> Result<()> {
    match (inferior.run.stop(), requested) {
        (Some(current), Some(requested)) if current.id == requested => Ok(()),
        (Some(_), Some(_)) => Err(Error::StaleStop),
        (Some(_), None) => Ok(()),
        (None, _) => Err(Error::NotStopped),
    }
}

pub(super) fn validate_resumable(inferior: &Inferior) -> Result<()> {
    if inferior
        .run
        .stop()
        .is_some_and(|stop| matches!(stop.reason, StopReason::Unclassifiable { .. }))
    {
        return Err(Error::UnclassifiableStop);
    }

    validate_image_current(inferior)
}

pub(super) fn validate_image_current(inferior: &Inferior) -> Result<()> {
    if let Some(reason) = &inferior.unfollowed_exec {
        return Err(backend_error(TargetError::UnsupportedExec(reason.clone())));
    }

    Ok(())
}

pub(super) fn validate_stopped_thread(inferior: &Inferior, pid: Pid) -> Result<()> {
    let thread = inferior
        .threads
        .get(&pid)
        .ok_or_else(|| Error::UnknownThread(debug_thread_id(pid)))?;
    if matches!(thread.state, NativeThreadState::Stopped) {
        Ok(())
    } else {
        Err(Error::NotStopped)
    }
}

pub(super) fn scoped_threads(inferior: &Inferior, scope: ResumeScope) -> Result<BTreeSet<Pid>> {
    match scope {
        ResumeScope::Process(requested) => {
            validate_process(inferior, requested)?;
            Ok(inferior.threads.keys().copied().collect())
        }
        ResumeScope::Thread(thread) => {
            let pid = debug_pid(thread)?;
            validate_stopped_thread(inferior, pid)?;
            Ok(BTreeSet::from([pid]))
        }
    }
}
