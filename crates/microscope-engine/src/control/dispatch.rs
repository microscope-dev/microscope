use super::classify::{is_stopping_signal_for, is_superseded};
use super::session::{Session, Shutdown};
use super::signals::Signal;
use crate::ThreadId as Pid;
use crate::backend::ControllerMessage;
use crate::inspect::selected_frame;
use crate::protocol::{
    ConfigRequest, ControlRequest, DebuggerEvent, ExitStatus, InferiorState, InspectRequest,
    ProcessId, Request, ResumeScope, StateSnapshot, StopId, StopReason, ThreadSnapshot,
    ThreadState as ObservableThreadState,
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
                    .and_then(|()| inspector::interrupts::interrupt_expired(self, now))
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
        match request {
            ControlRequest::AddBreakpoint {
                spec,
                options,
                reply,
            } => {
                internal_stops::edit(
                    self,
                    Edit::AddBreakpoint {
                        spec,
                        options,
                        reply,
                    },
                );
            }

            ControlRequest::SetBreakpointCondition {
                id,
                condition,
                reply,
            } => {
                let _ = reply.send(breakpoints::set_breakpoint_condition(self, id, condition));
            }

            ControlRequest::SetBreakpointHitCondition {
                id,
                hit_condition,
                reply,
            } => {
                let _ = reply.send(breakpoints::set_breakpoint_hit_condition(
                    self,
                    id,
                    hit_condition,
                ));
            }

            ControlRequest::SetBreakpointLogMessage {
                id,
                log_message,
                reply,
            } => {
                let _ = reply.send(breakpoints::set_breakpoint_log_message(
                    self,
                    id,
                    log_message,
                ));
            }
            ControlRequest::SetBreakpointEnabled { id, enabled, reply } => {
                internal_stops::edit(self, Edit::SetBreakpointEnabled { id, enabled, reply });
            }
            ControlRequest::RemoveBreakpoint { id, reply } => {
                internal_stops::edit(self, Edit::RemoveBreakpoint { id, reply });
            }
            ControlRequest::RemoveAllBreakpoints { reply } => {
                internal_stops::edit(self, Edit::RemoveAllBreakpoints { reply });
            }

            ControlRequest::ResolveWatchTarget {
                expression,
                stop_id,
                context,
                frame,
                reply,
            } => {
                let _ = reply.send(
                    crate::inspect::runtimes::context_thread(&self.target_view(), stop_id, context)
                        .and_then(|pid| {
                            evaluation::resolve_watch_target(self, stop_id, pid, frame, &expression)
                        }),
                );
            }

            ControlRequest::AddWatchpoint {
                spec,
                access,
                options,
                reply,
            } => {
                internal_stops::edit(
                    self,
                    Edit::AddWatchpoint {
                        spec,
                        access,
                        options,
                        reply,
                    },
                );
            }

            ControlRequest::SetWatchpointCondition {
                id,
                condition,
                reply,
            } => {
                let _ = reply.send(watchpoints::set_watchpoint_condition(self, id, condition));
            }

            ControlRequest::SetWatchpointHitCondition {
                id,
                hit_condition,
                reply,
            } => {
                let _ = reply.send(watchpoints::set_watchpoint_hit_condition(
                    self,
                    id,
                    hit_condition,
                ));
            }
            ControlRequest::SetWatchpointEnabled { id, enabled, reply } => {
                internal_stops::edit(self, Edit::SetWatchpointEnabled { id, enabled, reply });
            }
            ControlRequest::RemoveWatchpoint { id, reply } => {
                internal_stops::edit(self, Edit::RemoveWatchpoint { id, reply });
            }
            ControlRequest::RemoveAllWatchpoints { reply } => {
                internal_stops::edit(self, Edit::RemoveAllWatchpoints { reply });
            }
            ControlRequest::ReleaseOnShutdown { reply } => {
                self.ending = Ending::Release;
                let _ = reply.send(Ok(()));
            }

            ControlRequest::AddCatchpoint {
                calls,
                phase,
                condition,
                reply,
            } => {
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
            ControlRequest::RemoveCatchpoint { id, reply } => {
                internal_stops::edit(self, Edit::RemoveCatchpoint { id, reply });
            }
            ControlRequest::Launch { options, reply } => {
                lifecycle::start(self, Start::Launch(*options, reply));
            }
            ControlRequest::Attach {
                process_id,
                observe,
                reply,
            } => lifecycle::start(
                self,
                Start::Attach {
                    requested: process_id,
                    observe,
                    reply,
                },
            ),
            ControlRequest::LaunchByExec {
                process_id,
                stop_at_entry,
                release,
                reply,
            } => lifecycle::start(
                self,
                Start::LaunchByExec {
                    requested: process_id,
                    stop_at_entry,
                    release,
                    reply,
                },
            ),
            ControlRequest::Continue {
                process_id,
                stop_id,
                scope,
                exception,
                reply,
            } => run_control::resume(self, process_id, stop_id, scope, exception, reply),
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
            ControlRequest::Jump {
                process_id,
                stop_id,
                context,
                spec,
                reply,
            } => match crate::inspect::runtimes::context_thread(
                &self.target_view(),
                stop_id,
                context,
            ) {
                Ok(pid) => writes::jump(self, process_id, stop_id, pid, spec, reply),
                Err(error) => {
                    let _ = reply.send(Err(error));
                }
            },
            ControlRequest::Pause { process_id, reply } => {
                let _ = reply.send(run_control::begin_pause(self, process_id));
            }
            ControlRequest::WriteMemory {
                process_id,
                stop_id,
                address,
                bytes,
                reply,
            } => {
                let _ = reply.send(writes::write_memory(
                    self, process_id, stop_id, address, &bytes,
                ));
            }
            ControlRequest::EvaluateCall {
                stop_id,
                context,
                frame,
                expression,
                reply,
            } => {
                super::eval_call::begin_eval_call(self, stop_id, context, frame, expression, reply);
            }
            ControlRequest::Kill { reply } => lifecycle::kill(self, reply),
            ControlRequest::Terminate { reply } => {
                let _ = reply.send(lifecycle::terminate(self));
            }
        }
    }
}

impl<P: TargetRead> Controller<P> {
    fn handle_shared_config_request(&mut self, config: ConfigRequest) {
        match config {
            ConfigRequest::SetViews { views, reply } => {
                follow::share(self, follow::Setting::Views(Arc::clone(&views)));
                self.views.replace(views);
                let _ = reply.send(Ok(()));
            }
            ConfigRequest::EnableViews { enabled, reply } => {
                follow::share(self, follow::Setting::ViewsEnabled(enabled));
                self.views.enabled = enabled;
                let _ = reply.send(Ok(()));
            }
            ConfigRequest::SetStepIntoRuntime { enter, reply } => {
                follow::share(self, follow::Setting::StepIntoRuntime(enter));
                let _ = reply.send(Ok(std::mem::replace(
                    &mut self.steps.step_into_runtime,
                    enter,
                )));
            }
            ConfigRequest::SetStepSkips { skips, reply } => {
                follow::share(self, follow::Setting::StepSkips(skips.clone()));
                self.steps.step_skips = skips;
                let _ = reply.send(Ok(()));
            }
            ConfigRequest::SelectContext {
                stop_id,
                context,
                reply,
            } => {
                let result = self.select_context(stop_id, context);
                let _ = reply.send(result);
            }
            ConfigRequest::SelectFrame {
                stop_id,
                context,
                frame,
                reply,
            } => {
                let result = self.select_frame(stop_id, context, frame);
                let _ = reply.send(result);
            }
            ConfigRequest::SetSignalPolicy {
                signal,
                policy,
                reply,
            } => {
                let os = self.ptrace.target().os;
                let _ = reply.send(match Signal::from_code_for(os, signal) {
                    Some(signal) => {
                        follow::share(self, follow::Setting::Signal(signal, policy));
                        Ok(self.traps.signals.set(signal, policy))
                    }
                    None => Err(Error::UnknownSignal(signal)),
                });
            }
            ConfigRequest::SetExceptionStops { stops, reply } => {
                let _ = reply.send(Ok(std::mem::replace(
                    &mut self.runtimes.exception_stops,
                    stops,
                )));
            }
            ConfigRequest::SetExecStops { stops, reply } => {
                let _ = reply.send(Ok(std::mem::replace(&mut self.traps.exec_stops, stops)));
            }
        }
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
            other @ WaitEvent::Continued(_) => Err(backend_error(TargetError::UnexpectedWait(
                format!("{other:?}"),
            ))),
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
            .map(|(&pid, thread)| ThreadSnapshot {
                id: debug_thread_id(pid),
                name: thread.name.clone(),
                activity: matches!(thread.state, NativeThreadState::Stopped)
                    .then(|| {
                        process
                            .and_then(|p| crate::inspect::runtimes::thread_activity(&view, p, pid))
                    })
                    .flatten(),
                labels: if matches!(thread.state, NativeThreadState::Stopped) {
                    process.map_or_else(
                        || Arc::from([]),
                        |p| crate::inspect::runtimes::thread_labels(&view, p, pid),
                    )
                } else {
                    Arc::from([])
                },
                state: if matches!(thread.state, NativeThreadState::Stopped) {
                    ObservableThreadState::Stopped {
                        reason: thread.reason.clone(),
                    }
                } else {
                    ObservableThreadState::Running
                },
            })
            .collect::<Vec<_>>()
            .into();

        StateSnapshot {
            revision: self.revision,
            inferior: state,
            stop_id: inferior.run.stop().map(|stop| stop.id),
            selected: inferior.run.stop().map(|stop| stop.selected),
            selected_frame: inferior.run.stop().map(selected_frame),
            threads,
            presentation: inferior.run.stop().and_then(|stop| {
                stop.selected_thread
                    .and_then(|pid| stop.presentations.get(&pid))
                    .cloned()
            }),
            breakpoints: breakpoints::breakpoint_snapshot(self),
            watchpoints: inferior
                .traps
                .watch
                .watchpoints
                .values()
                .map(|record| record.watchpoint.clone())
                .collect::<Vec<_>>()
                .into(),
            catchpoints: self.traps.catchpoints.values().cloned().collect(),
        }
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
