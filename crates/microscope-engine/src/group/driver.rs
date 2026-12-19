use crate::backend::{GroupNotice, Joined};
use crate::{
    Breakpoint, BreakpointId, BreakpointOptions, Debugger, DebuggerEvent, DebuggerHandle, Error,
    ExceptionDisposition, InferiorState, ProcessId, Result, ResumeScope, StopReason, StopScope,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use tokio::sync::{broadcast, mpsc};

use super::{
    Command, GroupEvent, GroupExecutionId, GroupStop, Live, Member, MemberNumber, MemberState,
    MemberStop, Run, Settings, Shared, StopAction, Stops,
};

pub(super) enum Internal {
    Event(MemberNumber, DebuggerEvent),
    PauseFailed(MemberNumber),

    Lagged(MemberNumber),

    Ended(MemberNumber),
}

/// Single-task actor that owns all live member [`Debugger`] instances.
///
/// Its `select!` loop is biased toward internal member events and backend
/// notices so state transitions settle before serving new external commands.
pub(super) struct Driver {
    pub(super) shared: Arc<Shared>,
    pub(super) root: DebuggerHandle,
    pub(super) events: broadcast::Sender<GroupEvent>,
    pub(super) members: BTreeMap<MemberNumber, Live>,
    pub(super) next_number: MemberNumber,
    pub(super) stops: Stops<Command>,

    pub(super) execution: Option<GroupExecutionId>,
    pub(super) next_execution: u64,
    pub(super) internal: (
        mpsc::UnboundedSender<Internal>,
        mpsc::UnboundedReceiver<Internal>,
    ),
}

impl Driver {
    pub(super) fn new(
        shared: Arc<Shared>,
        events: broadcast::Sender<GroupEvent>,
        root: Debugger,
        stops: StopScope,
    ) -> Self {
        let handle = root.handle();
        let mut driver = Self {
            shared,
            root: handle.clone(),
            events,
            members: BTreeMap::new(),
            next_number: 2,
            stops: Stops::new(stops),
            execution: None,
            next_execution: 0,
            internal: mpsc::unbounded_channel(),
        };
        driver.forward(1, &handle);
        driver.members.insert(
            1,
            Live {
                debugger: root,
                handle,
                process: None,
                seen: None,
                resynced: 0,
                mirrored: BTreeMap::new(),
                run: Run::Stopped,
            },
        );
        driver
    }

    pub(super) async fn run(
        mut self,
        mut notices: mpsc::UnboundedReceiver<GroupNotice>,
        mut commands: mpsc::UnboundedReceiver<Command>,
    ) {
        loop {
            tokio::select! {
                biased;
                Some(internal) = self.internal.1.recv() => self.internal(internal).await,
                Some(notice) = notices.recv() => self.notice(notice).await,
                command = commands.recv() => match command {
                    Some(Command::Shutdown(reply)) => {
                        let _ = reply.send(self.shutdown().await);
                        return;
                    }
                    Some(command) => self.serve(command).await,
                    None => {
                        let _ = self.shutdown().await;
                        return;
                    }
                },
            }
        }
    }

    pub(super) async fn internal(&mut self, internal: Internal) {
        match internal {
            Internal::Event(member, event) => self.event(member, event).await,
            Internal::PauseFailed(member) => self.paused(member, None),
            Internal::Lagged(member) => self.resync(member).await,
            Internal::Ended(member) => self.ended(member),
        }
        self.after_internal().await;
    }

    pub(super) async fn serve(&mut self, command: Command) {
        match command {
            command @ (Command::ContinueAll(..) | Command::ResumeAll(..)) => {
                self.resume(command).await;
            }
            Command::Detach(number, reply) => {
                let _ = reply.send(self.detach(number).await);
            }
            Command::PauseAll(reply) => {
                if self.members.values().any(|live| live.run == Run::Running) {
                    if self.execution.is_none() && self.stops.is_running() {
                        self.next_execution += 1;
                        self.execution = Some(GroupExecutionId(self.next_execution));
                    }
                    let execution = self.execution;
                    self.pause_all(None);
                    let _ = reply.send(Ok(execution));
                } else {
                    let root = self.root.clone();
                    tokio::spawn(async move {
                        let paused = match root.pause().await {
                            Ok(_) | Err(Error::AlreadyStopped) => Ok(None),
                            Err(error) => Err(error),
                        };
                        let _ = reply.send(paused);
                    });
                }
            }
            Command::Shutdown(reply) => {
                let _ = reply.send(self.shutdown().await);
            }
        }
    }

    pub(super) fn forward(&self, member: MemberNumber, handle: &DebuggerHandle) {
        let mut events = handle.subscribe();
        let handle = handle.clone();
        let internal = self.internal.0.clone();
        tokio::spawn(async move {
            loop {
                let event = tokio::select! {
                    biased;
                    event = events.recv() => event,
                    () = handle.ended() => {
                        loop {
                            match events.try_recv() {
                                Ok(event) => {
                                    let _ = internal.send(Internal::Event(member, event));
                                }
                                Err(broadcast::error::TryRecvError::Lagged(_)) => {
                                    let _ = internal.send(Internal::Lagged(member));
                                }
                                Err(
                                    broadcast::error::TryRecvError::Empty
                                    | broadcast::error::TryRecvError::Closed,
                                ) => break,
                            }
                        }
                        let _ = internal.send(Internal::Ended(member));
                        return;
                    }
                    () = internal.closed() => return,
                };
                match event {
                    Ok(event) => {
                        if internal.send(Internal::Event(member, event)).is_err() {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        if internal.send(Internal::Lagged(member)).is_err() {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        });
    }

    pub(super) async fn resync(&mut self, number: MemberNumber) {
        let Some(handle) = self.members.get(&number).map(|live| live.handle.clone()) else {
            return;
        };
        let Ok(snapshot) = handle.snapshot().await else {
            return;
        };

        let applies = snapshot.inferior.live_process().is_some();
        if let Some(live) = self.members.get_mut(&number)
            && applies
        {
            live.resynced = snapshot.revision;
        }

        match snapshot.inferior {
            InferiorState::NotStarted
            | InferiorState::Exited { .. }
            | InferiorState::Detached { .. } => {}
            InferiorState::Running { process_id, .. } => {
                self.adopt_process(number, process_id);
                self.set_running(number, true);
                self.stops.continued(number);
                self.shared
                    .update(number, |member| member.state = MemberState::Running);

                if self.stops.awaits(number) {
                    self.pause(number, &handle);
                }
            }
            InferiorState::Stopped {
                process_id,
                stop_id,
                reason,
                ..
            } => {
                self.adopt_process(number, process_id);

                if self
                    .members
                    .get(&number)
                    .is_some_and(|live| live.seen.is_some_and(|seen| stop_id > seen))
                {
                    self.stops.continued(number);
                }
                self.stop_event(number, stop_id, reason).await;
            }
        }

        if number == 1 {
            self.mirror_all().await;
        }
    }

    pub(super) fn adopt_process(&mut self, number: MemberNumber, process: ProcessId) {
        let Some(live) = self.members.get_mut(&number) else {
            return;
        };
        if live.process == Some(process) {
            return;
        }
        live.process = Some(process);
        if live.run == Run::Gone {
            live.run = Run::Stopped;
        }
        let command = command_line(process);
        self.shared.update(number, |member| {
            member.process = Some(process);
            if !command.is_empty() {
                member.command = command;
            }
        });
    }

    pub(super) fn ended(&mut self, number: MemberNumber) {
        let Some(live) = self.members.get_mut(&number) else {
            return;
        };
        if live.run == Run::Gone {
            return;
        }
        live.run = Run::Gone;
        self.shared
            .update(number, |member| member.state = MemberState::Lost);
        self.emit(GroupEvent::MemberLost { member: number });
        self.paused(number, None);
        self.check_exited();
    }

    pub(super) fn emit(&self, event: GroupEvent) {
        record!("group event {event:?}");
        match event {
            GroupEvent::ProcessUnfollowed { .. } => {
                self.shared.unfollowed.store(true, Ordering::Relaxed);
            }
            GroupEvent::BreakpointNotMirrored { .. } => {
                self.shared.unmirrored.store(true, Ordering::Relaxed);
            }
            _ => {}
        }
        let _ = self.events.send(event);
    }

    pub(super) async fn notice(&mut self, notice: GroupNotice) {
        match notice {
            GroupNotice::Joined(joined) => self.join(joined).await,
            GroupNotice::Watched {
                process,
                parent,
                program,
            } => {
                let left = self
                    .shared
                    .members
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .rev()
                    .find(|member| {
                        member.process == Some(process)
                            && !matches!(
                                member.state,
                                MemberState::Exited(_) | MemberState::Watched(_)
                            )
                    })
                    .map(|member| member.number);
                if let Some(number) = left
                    && let Some(live) = self.members.get_mut(&number)
                {
                    live.run = Run::Gone;
                    self.shared.update(number, |member| {
                        member.state = MemberState::Watched(program.clone());
                    });
                    self.emit(GroupEvent::MemberWatched {
                        member: number,
                        program,
                    });
                    self.paused(number, None);
                    self.check_exited();
                } else {
                    self.emit(GroupEvent::ProcessWatched {
                        process,
                        parent,
                        program,
                    });
                }
            }
            GroupNotice::Unfollowed {
                process,
                program,
                reason,
            } => self.emit(GroupEvent::ProcessUnfollowed {
                process,
                program,
                reason,
            }),
        }
    }

    pub(super) async fn join(&mut self, joined: Joined) {
        let process = joined.process;
        let parent = joined.parent.and_then(|parent| self.number_of(parent));
        let executed = joined.executed.clone();
        let started = Debugger::joined(joined);
        let Ok((debugger, started)) = started else {
            return;
        };

        let handle = debugger.handle();
        let number = self.next_number;
        self.next_number += 1;
        self.forward(number, &handle);

        let ready = started.wait().await;
        let mut live = Live {
            debugger,
            handle: handle.clone(),
            process: Some(process),
            seen: None,
            resynced: 0,
            mirrored: BTreeMap::new(),
            run: Run::Stopped,
        };
        let mut failures = Vec::new();
        match ready {
            Ok(()) => {
                live.seen = handle
                    .snapshot()
                    .await
                    .ok()
                    .and_then(|snapshot| snapshot.stop_id);
                if let Ok(snapshot) = self.root.snapshot().await {
                    failures = mirror(&self.shared, number, &snapshot.breakpoints, &mut live).await;
                }
            }
            #[cfg_attr(
                not(debug_assertions),
                expect(unused_variables, reason = "only recorded")
            )]
            Err(error) => {
                record!("member {number} did not start: {error}");
                live.run = Run::Gone;
            }
        }

        let command = command_line(process);
        let mut member = Member {
            number,
            process: Some(process),
            parent,
            executed: executed.clone(),
            command,
            state: if live.run == Run::Gone {
                MemberState::Detached
            } else {
                MemberState::Running
            },
        };
        let resume = live.run != Run::Gone && self.stops.is_running();
        if resume {
            if continue_stopped(&handle, |_| true).await.is_ok() {
                live.run = Run::Running;
            }
        } else if let Ok(snapshot) = handle.snapshot().await
            && let InferiorState::Stopped { reason, .. } = snapshot.inferior
        {
            member.state = MemberState::Stopped(reason);
        }

        self.shared
            .members
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(member);
        self.shared
            .handles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(number, handle.clone());
        self.members.insert(number, live);

        self.emit(GroupEvent::MemberJoined {
            member: number,
            process,
            parent,
            executed,
        });
        for failure in failures {
            self.emit(failure);
        }
    }

    pub(super) fn number_of(&self, process: ProcessId) -> Option<MemberNumber> {
        self.shared
            .members
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .rev()
            .find(|member| member.process == Some(process))
            .map(|member| member.number)
    }

    pub(super) async fn event(&mut self, number: MemberNumber, event: DebuggerEvent) {
        let Some(live) = self.members.get(&number) else {
            return;
        };
        if event.revision() <= live.resynced {
            return;
        }

        match event {
            DebuggerEvent::InferiorLaunched { process_id, .. } => {
                self.started(number, process_id);
            }
            DebuggerEvent::InferiorAttached { process_id, .. } => {
                self.started(number, process_id);
                self.set_running(number, false);
            }
            DebuggerEvent::InferiorContinued { .. } => {
                self.set_running(number, true);
                self.stops.continued(number);
                self.shared
                    .update(number, |member| member.state = MemberState::Running);
            }
            DebuggerEvent::InferiorStopped {
                reason, stop_id, ..
            } => self.stop_event(number, stop_id, reason).await,
            DebuggerEvent::InferiorExited { status, .. } => {
                if let Some(live) = self.members.get_mut(&number) {
                    live.run = Run::Gone;
                }
                let state = MemberState::Exited(status.clone());
                self.shared.update(number, |member| member.state = state);
                self.emit(GroupEvent::MemberExited {
                    member: number,
                    status,
                });
                self.paused(number, None);
                self.check_exited();
            }
            DebuggerEvent::InferiorDetached { .. } => {
                if let Some(live) = self.members.get_mut(&number) {
                    live.run = Run::Gone;
                }
                self.shared.update(number, |member| {
                    if !matches!(member.state, MemberState::Watched(_)) {
                        member.state = MemberState::Detached;
                    }
                });
                self.paused(number, None);
                self.check_exited();
            }
            DebuggerEvent::BreakpointsChanged { .. } if number == 1 => self.mirror_all().await,
            _ => {}
        }
    }

    pub(super) async fn stop_event(
        &mut self,
        number: MemberNumber,
        stop_id: crate::StopId,
        reason: StopReason,
    ) {
        let Some(live) = self.members.get_mut(&number) else {
            return;
        };
        if Some(stop_id) <= live.seen {
            return;
        }
        live.seen = Some(stop_id);

        self.set_running(number, false);
        let state = MemberState::Stopped(reason.clone());
        self.shared.update(number, |member| member.state = state);
        self.end_temporaries(number, &reason).await;
        self.stopped(MemberStop {
            member: number,
            stop: stop_id,
            reason,
        });
    }

    pub(super) fn started(&mut self, number: MemberNumber, process: ProcessId) {
        if let Some(live) = self.members.get_mut(&number) {
            live.run = Run::Running;
            live.process = Some(process);
        }
        let command = command_line(process);
        self.shared.update(number, |member| {
            member.process = Some(process);
            member.state = MemberState::Running;
            if !command.is_empty() {
                member.command = command;
            }
        });
    }

    pub(super) fn set_running(&mut self, number: MemberNumber, running: bool) {
        if let Some(live) = self.members.get_mut(&number)
            && live.run != Run::Gone
        {
            live.run = if running { Run::Running } else { Run::Stopped };
        }
    }

    pub(super) fn stopped(&mut self, stop: MemberStop) {
        match self.stops.stopped(stop) {
            Some(StopAction::Report(stop)) => self.report(stop),
            Some(StopAction::PauseOthers(stop)) => self.pause_all(Some(stop)),
            None => {}
        }
    }

    pub(super) fn report(&mut self, stop: MemberStop) {
        let reported = GroupStop {
            member: stop.member,
            stop: stop.stop,
            execution: self.execution.take(),
            reason: stop.reason,
        };
        *self
            .shared
            .last_stop
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(reported.clone());
        self.emit(GroupEvent::GroupStopped {
            member: reported.member,
            stop: reported.stop,
            execution: reported.execution,
            reason: reported.reason,
        });
    }

    pub(super) fn pause_all(&mut self, first: Option<MemberStop>) {
        let stopped = first.as_ref().map(|first| first.member);
        let mut waiting = BTreeSet::new();
        for (&number, live) in &self.members {
            if Some(number) == stopped || live.run != Run::Running {
                continue;
            }

            waiting.insert(number);
            self.pause(number, &live.handle);
        }

        let stop = self.stops.pause_all(first, waiting);
        self.settled(stop);
    }

    pub(super) fn settled(&mut self, stop: Option<MemberStop>) {
        match stop {
            Some(stop) => self.report(stop),
            None if self.stops.is_running() => self.execution = None,
            None => {}
        }
    }

    pub(super) fn pause(&self, number: MemberNumber, handle: &DebuggerHandle) {
        let handle = handle.clone();
        let internal = self.internal.0.clone();
        tokio::spawn(async move {
            if let Err(error) = handle.pause().await
                && !matches!(error, Error::AlreadyStopped)
            {
                record!("member {number} pause failed: {error}");
                let _ = internal.send(Internal::PauseFailed(number));
            }
        });
    }

    pub(super) fn paused(&mut self, number: MemberNumber, stop: Option<MemberStop>) {
        let was_stopping = self.stops.is_stopping();
        let stop = self.stops.paused(number, stop);
        if was_stopping {
            self.settled(stop);
        }
    }

    pub(super) async fn resume_observed(
        &mut self,
        number: MemberNumber,
        stop: crate::StopId,
    ) -> Result<()> {
        let live = self
            .members
            .get_mut(&number)
            .ok_or(Error::UnknownMember(number))?;
        let process = live
            .process
            .filter(|_| live.run != Run::Gone)
            .ok_or(Error::NotRunning)?;

        live.handle
            .continue_execution(
                stop,
                ResumeScope::Process(process),
                ExceptionDisposition::Pass,
            )
            .await?;

        debug_assert!(
            Some(stop) >= live.seen,
            "member {number} resumed at {stop}, older than its stop {:?}",
            live.seen
        );
        live.seen = Some(stop);
        live.run = Run::Running;
        Ok(())
    }

    pub(super) async fn still_at(&self, number: MemberNumber, stop: crate::StopId) -> Result<()> {
        let live = self
            .members
            .get(&number)
            .ok_or(Error::UnknownMember(number))?;
        match live.handle.snapshot().await?.inferior {
            InferiorState::Stopped { stop_id, .. } if stop_id == stop => Ok(()),
            InferiorState::Stopped { .. } => Err(Error::StaleStop),
            _ => Err(Error::NotStopped),
        }
    }

    pub(super) async fn after_internal(&mut self) {
        for command in self.stops.take_deferred() {
            self.resume(command).await;
        }
    }

    pub(super) async fn resume(&mut self, command: Command) {
        let Some(command) = self.stops.defer(command) else {
            return;
        };

        self.next_execution += 1;
        let execution = GroupExecutionId(self.next_execution);
        let previous = self.execution.replace(execution);
        let begun = |driver: &mut Self, result: Result<()>| {
            if result.is_err() && driver.execution == Some(execution) {
                driver.execution = previous;
            }
            result.map(|()| execution)
        };

        match command {
            Command::ContinueAll(None, reply) => {
                let continued = self.continue_all(None).await;
                let _ = reply.send(begun(self, continued));
            }
            Command::ContinueAll(Some((number, stop)), reply) => {
                let (observed, shown) = if self.stops.has_pending() {
                    (self.still_at(number, stop).await, Some((number, stop)))
                } else {
                    (self.resume_observed(number, stop).await, None)
                };
                let continued = match observed {
                    Ok(()) => self.continue_rest(shown).await,
                    Err(error) => Err(error),
                };
                let _ = reply.send(begun(self, continued));
            }
            Command::ResumeAll(observed, reply) => {
                let resumed = match observed {
                    Some((number, stop)) => self.resume_observed(number, stop).await,
                    None => Ok(()),
                };
                if let Err(error) = resumed {
                    let _ = reply.send(begun(self, Err(error)));
                    return;
                }

                self.stops.discard_pending();
                let continued = if observed.is_some() {
                    self.continue_rest(None).await
                } else {
                    self.continue_all(None).await
                };
                let _ = reply.send(begun(self, continued));
            }
            _ => {}
        }
    }

    pub(super) async fn continue_rest(
        &mut self,
        shown: Option<(MemberNumber, crate::StopId)>,
    ) -> Result<()> {
        match self.continue_all(shown).await {
            Err(_) if shown.is_none() => Ok(()),
            Err(Error::NotStopped) => Ok(()),
            result => result,
        }
    }

    pub(super) async fn continue_all(
        &mut self,
        shown: Option<(MemberNumber, crate::StopId)>,
    ) -> Result<()> {
        let mut current = BTreeMap::new();
        for number in self.stops.pending_members() {
            if let Some(live) = self
                .members
                .get(&number)
                .filter(|live| live.run != Run::Gone)
                && let Ok(snapshot) = live.handle.snapshot().await
                && let InferiorState::Stopped { stop_id, .. } = snapshot.inferior
            {
                current.insert(number, stop_id);
            }
        }
        if let Some(stop) = self
            .stops
            .continue_all(|stop| current.get(&stop.member) == Some(&stop.stop))
        {
            self.report(stop);
            return Ok(());
        }

        let mut resumed = false;
        let mut failure = None;
        for (&number, live) in &mut self.members {
            let shown = shown
                .filter(|(member, _)| *member == number)
                .map(|(_, stop)| stop);
            if live.run == Run::Gone || (live.run == Run::Running && shown.is_none()) {
                continue;
            }

            let seen = live.seen;
            let resumable = |stop| Some(stop) == seen || Some(stop) == shown;
            match continue_stopped(&live.handle, resumable).await {
                Ok(stop) => {
                    live.seen = live.seen.max(Some(stop));
                    live.run = Run::Running;
                    resumed = true;
                }
                Err(Error::NotRunning | Error::NotStopped) => {}
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }

        match (resumed, failure) {
            (true, _) => Ok(()),
            (false, Some(error)) => Err(error),
            (false, None) => Err(Error::NotStopped),
        }
    }

    pub(super) async fn end_temporaries(&mut self, number: MemberNumber, reason: &StopReason) {
        let StopReason::Breakpoint { hits, .. } = reason else {
            return;
        };
        if number == 1 {
            return;
        }

        let Some(live) = self.members.get_mut(&number) else {
            return;
        };
        let ended = live
            .mirrored
            .iter()
            .filter(|(_, (copy, settings))| {
                settings.temporary && hits.iter().any(|hit| hit.breakpoint == *copy)
            })
            .map(|(original, _)| *original)
            .collect::<Vec<_>>();
        for original in ended {
            live.mirrored.remove(&original);
            let _ = self.root.remove_breakpoint(original).await;
        }
    }

    pub(super) async fn mirror_all(&mut self) {
        let Ok(snapshot) = self.root.snapshot().await else {
            return;
        };

        let mut failures = Vec::new();
        for (&number, live) in self.members.iter_mut().filter(|(number, _)| **number != 1) {
            if live.run != Run::Gone {
                failures.extend(mirror(&self.shared, number, &snapshot.breakpoints, live).await);
            }
        }
        for failure in failures {
            self.emit(failure);
        }
    }

    pub(super) fn check_exited(&self) {
        if self.members.values().all(|live| live.run == Run::Gone) {
            self.emit(GroupEvent::GroupExited);
        }
    }

    pub(super) async fn detach(&mut self, number: MemberNumber) -> Result<()> {
        if number == 1 {
            return Err(Error::RootDetached);
        }

        let Some(live) = self.members.get(&number) else {
            return Err(Error::UnknownMember(number));
        };
        if live.run == Run::Gone {
            return Err(Error::NotRunning);
        }
        if live.run == Run::Running {
            return Err(Error::NotStopped);
        }

        live.handle
            .request(|reply| {
                crate::protocol::Request::Control(
                    crate::protocol::ControlRequest::ReleaseOnShutdown { reply },
                )
            })
            .await?;
        let Some(live) = self.members.remove(&number) else {
            return Err(Error::UnknownMember(number));
        };
        live.debugger.shutdown().await?;
        self.shared
            .update(number, |member| member.state = MemberState::Detached);
        self.shared
            .handles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&number);
        self.emit(GroupEvent::MemberDetached { member: number });
        self.check_exited();
        Ok(())
    }

    pub(super) async fn shutdown(&mut self) -> Result<()> {
        let mut result = Ok(());

        let numbers = self.members.keys().rev().copied().collect::<Vec<_>>();
        for number in numbers {
            if let Some(live) = self.members.remove(&number)
                && let Err(error) = live.debugger.shutdown().await
                && number == 1
            {
                result = Err(error);
            }
        }
        self.shared
            .handles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();

        result
    }
}

async fn continue_stopped(
    handle: &DebuggerHandle,
    resumable: impl Fn(crate::StopId) -> bool,
) -> Result<crate::StopId> {
    let snapshot = handle.snapshot().await?;
    let InferiorState::Stopped {
        process_id,
        stop_id,
        ..
    } = snapshot.inferior
    else {
        return Err(Error::NotStopped);
    };
    if !resumable(stop_id) {
        return Err(Error::NotStopped);
    }

    handle
        .continue_execution(
            stop_id,
            ResumeScope::Process(process_id),
            ExceptionDisposition::Pass,
        )
        .await
        .map(|_| stop_id)
}

async fn mirror(
    shared: &Shared,
    number: MemberNumber,
    breakpoints: &[Breakpoint],
    live: &mut Live,
) -> Vec<GroupEvent> {
    let mut failures = Vec::new();
    let mut failed = |breakpoint: BreakpointId, error: &Error| {
        let reason = match error {
            Error::BreakpointNotFound(_) => "the member no longer has its copy".to_owned(),
            error => error.to_string(),
        };
        failures.push(GroupEvent::BreakpointNotMirrored {
            member: number,
            breakpoint,
            reason,
        });
    };

    let mut copies = BTreeMap::new();
    let handle = live.handle.clone();
    let current = breakpoints
        .iter()
        .map(|breakpoint| breakpoint.id)
        .collect::<BTreeSet<_>>();

    let removed = live
        .mirrored
        .keys()
        .filter(|id| !current.contains(id))
        .copied()
        .collect::<Vec<_>>();
    for id in removed {
        let Some(&(copy, _)) = live.mirrored.get(&id) else {
            continue;
        };
        match handle.remove_breakpoint(copy).await {
            Ok(_) | Err(Error::BreakpointNotFound(_)) => {
                live.mirrored.remove(&id);
                copies.insert(copy, None);
            }
            Err(error) => failed(id, &error),
        }
    }

    for breakpoint in breakpoints {
        let settings = Settings::of(breakpoint);
        match live.mirrored.get(&breakpoint.id) {
            None => {
                let options = BreakpointOptions {
                    hit_condition: settings.hit_condition,
                    condition: settings.condition.clone(),
                    log_message: settings.log_message.clone(),
                    pending: true,
                    enabled: settings.enabled,
                    temporary: settings.temporary,
                };
                match handle
                    .add_breakpoint_with(breakpoint.spec.clone(), options)
                    .await
                {
                    Ok(copy) => {
                        live.mirrored.insert(breakpoint.id, (copy.id, settings));
                        copies.insert(copy.id, Some(breakpoint.id));
                    }
                    Err(error) => failed(breakpoint.id, &error),
                }
            }
            Some((copy, old)) if *old != settings => {
                let copy = *copy;

                let results = [
                    handle.set_breakpoint_enabled(copy, settings.enabled).await,
                    handle
                        .set_breakpoint_condition(copy, settings.condition.clone())
                        .await,
                    handle
                        .set_breakpoint_hit_condition(copy, settings.hit_condition)
                        .await,
                    handle
                        .set_breakpoint_log_message(copy, settings.log_message.clone())
                        .await,
                ];
                match results.into_iter().find_map(Result::err) {
                    None => {
                        live.mirrored.insert(breakpoint.id, (copy, settings));
                    }
                    Some(error) => failed(breakpoint.id, &error),
                }
            }
            Some(_) => {}
        }
    }

    let mut known = shared.copies.lock().unwrap_or_else(PoisonError::into_inner);
    for (copy, original) in copies {
        match original {
            Some(original) => known.insert((number, copy), original),
            None => known.remove(&(number, copy)),
        };
    }

    failures
}

fn command_line(process: ProcessId) -> String {
    crate::backend::process_cmdline(process)
        .map(|line| {
            line.split(|byte| *byte == 0)
                .filter(|argument| !argument.is_empty())
                .map(String::from_utf8_lossy)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod command_line_tests {
    use super::*;

    #[test]
    fn command_line_resolves_current_process_across_platforms() {
        let self_pid = ProcessId::new(u64::from(std::process::id()));
        let cmd = command_line(self_pid);
        assert!(
            !cmd.is_empty(),
            "expected non-empty command line for current process {self_pid}"
        );
    }
}
