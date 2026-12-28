//! Multi-process debugging session coordinator.
//!
//! Follows forks and execs according to [`FollowPolicy`], mirrors root
//! breakpoints onto child members, and coordinates group-wide stop and resume
//! barriers across member [`Debugger`] instances.

pub mod following;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use tokio::sync::{broadcast, mpsc, oneshot};

use crate::backend::{self};
use crate::{
    Breakpoint, BreakpointId, Debugger, DebuggerHandle, Error, ExitStatus, FollowPolicy, ProcessId,
    Program, Result, StopReason, StopScope,
};

pub type MemberNumber = u32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupStop {
    pub member: MemberNumber,
    pub stop: crate::StopId,
    pub execution: Option<GroupExecutionId>,
    pub reason: StopReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupExecutionId(u64);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupEvent {
    MemberJoined {
        member: MemberNumber,
        process: ProcessId,

        parent: Option<MemberNumber>,

        executed: Option<PathBuf>,
    },

    MemberExited {
        member: MemberNumber,
        status: ExitStatus,
    },

    MemberWatched {
        member: MemberNumber,
        program: PathBuf,
    },

    ProcessWatched {
        process: ProcessId,

        parent: Option<ProcessId>,
        program: PathBuf,
    },

    ProcessUnfollowed {
        process: ProcessId,
        program: PathBuf,
        reason: String,
    },

    BreakpointNotMirrored {
        member: MemberNumber,
        breakpoint: BreakpointId,
        reason: String,
    },

    GroupStopped {
        member: MemberNumber,
        stop: crate::StopId,
        execution: Option<GroupExecutionId>,
        reason: StopReason,
    },

    /// A member's process was released to run on its own.
    MemberDetached { member: MemberNumber },

    /// A member's debugger session was lost.
    MemberLost { member: MemberNumber },

    /// Every member has exited or left; watched processes may still run.
    GroupExited,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemberState {
    NotStarted,
    Running,
    Stopped(StopReason),
    Exited(ExitStatus),

    Watched(PathBuf),

    Detached,

    Lost,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub number: MemberNumber,
    pub process: Option<ProcessId>,
    pub parent: Option<MemberNumber>,

    pub executed: Option<PathBuf>,

    pub command: String,
    pub state: MemberState,
}

pub struct ProcessGroup {
    handle: GroupHandle,
    task: Option<tokio::task::JoinHandle<()>>,
    backend: Option<backend::GroupBackend>,
}

#[derive(Clone)]
pub struct GroupHandle {
    shared: Arc<Shared>,
    commands: mpsc::UnboundedSender<Command>,
    events: broadcast::Sender<GroupEvent>,
    root: DebuggerHandle,

    stops: StopScope,
}

struct Shared {
    members: Mutex<Vec<Member>>,
    handles: Mutex<BTreeMap<MemberNumber, DebuggerHandle>>,

    copies: Mutex<BTreeMap<(MemberNumber, BreakpointId), BreakpointId>>,

    unfollowed: AtomicBool,
    unmirrored: AtomicBool,

    last_stop: Mutex<Option<GroupStop>>,
}

impl Shared {
    fn update(&self, number: MemberNumber, change: impl FnOnce(&mut Member)) {
        let mut members = self.members.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(member) = members.iter_mut().find(|member| member.number == number) {
            change(member);
        }
    }
}

enum Command {
    ContinueAll(
        Option<(MemberNumber, crate::StopId)>,
        oneshot::Sender<Result<GroupExecutionId>>,
    ),
    ResumeAll(
        Option<(MemberNumber, crate::StopId)>,
        oneshot::Sender<Result<GroupExecutionId>>,
    ),
    PauseAll(oneshot::Sender<Result<Option<GroupExecutionId>>>),
    Detach(MemberNumber, oneshot::Sender<Result<()>>),
    Shutdown(oneshot::Sender<Result<()>>),
}

impl ProcessGroup {
    pub fn new(program: Program, policy: FollowPolicy) -> Result<Self> {
        let stops = policy.stop;
        let (root, mut backend) = Debugger::for_group(program, policy)?;
        let notices = std::mem::replace(&mut backend.notices, mpsc::unbounded_channel().1);
        let handle = root.handle();
        let shared = Arc::new(Shared {
            members: Mutex::new(vec![Member {
                number: 1,
                process: None,
                parent: None,
                executed: None,
                command: handle.launched().display().to_string(),
                state: MemberState::NotStarted,
            }]),
            handles: Mutex::new(BTreeMap::from([(1, handle.clone())])),
            copies: Mutex::default(),
            unfollowed: AtomicBool::default(),
            unmirrored: AtomicBool::default(),
            last_stop: Mutex::default(),
        });
        let (commands, received) = mpsc::unbounded_channel();
        let (events, _) = broadcast::channel(crate::event_capacity());
        let task =
            Driver::new(Arc::clone(&shared), events.clone(), root, stops).run(notices, received);

        Ok(Self {
            handle: GroupHandle {
                shared,
                commands,
                events,
                root: handle,
                stops,
            },
            task: Some(tokio::spawn(task)),
            backend: Some(backend),
        })
    }

    pub async fn attach(
        process: ProcessId,
        executable: Option<&std::path::Path>,
        policy: FollowPolicy,
        debug_files: &crate::DebugFileOptions,
    ) -> Result<Self> {
        let program = Program::of_process(process, executable, debug_files).await?;
        let group = Self::new(program, policy)?;
        // An attached program outlives a killed debugger, and dies at the first
        // trap left in it. So plant none that nobody asked for.
        group
            .root
            .set_exception_stops(crate::ExceptionStops::NONE)
            .await?;
        let mut events = group.subscribe();
        let attached = group
            .root
            .request(|reply| {
                crate::protocol::Request::Control(crate::protocol::ControlRequest::Attach {
                    process_id: process,
                    observe: false,
                    reply,
                })
            })
            .await;

        let attached = match attached {
            Ok(_) => attach_seen(&mut events, &group.handle.shared, ATTACH_TIMEOUT).await,
            Err(error) => Err(error),
        };

        match attached {
            Ok(()) => Ok(group),
            Err(error) => {
                let _ = group.shutdown().await;
                Err(error)
            }
        }
    }

    #[must_use]
    pub fn handle(&self) -> GroupHandle {
        self.handle.clone()
    }

    pub async fn shutdown(mut self) -> Result<()> {
        let result = self.handle.command(Command::Shutdown).await;
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }

        if let Some(backend) = self.backend.take() {
            tokio::task::spawn_blocking(move || backend.join())
                .await
                .map_err(|_| Error::BackendThreadPanicked)??;
        }

        result
    }
}

impl std::ops::Deref for ProcessGroup {
    type Target = GroupHandle;

    fn deref(&self) -> &GroupHandle {
        &self.handle
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if self.task.take().is_some() {
            let (reply, _) = oneshot::channel();
            let _ = self.handle.commands.send(Command::Shutdown(reply));
        }
    }
}

impl GroupHandle {
    #[must_use]
    pub fn root(&self) -> DebuggerHandle {
        self.root.clone()
    }

    #[must_use]
    pub fn member(&self, number: MemberNumber) -> Option<DebuggerHandle> {
        self.shared
            .handles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&number)
            .cloned()
    }

    #[must_use]
    pub fn members(&self) -> Vec<Member> {
        self.shared
            .members
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn last_stop(&self) -> Option<GroupStop> {
        self.shared
            .last_stop
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn missed_a_process(&self) -> bool {
        self.shared.unfollowed.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn missed_a_breakpoint_change(&self) -> bool {
        self.shared.unmirrored.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn subscribe(&self) -> broadcast::Receiver<GroupEvent> {
        self.events.subscribe()
    }

    pub async fn continue_all(&self) -> Result<GroupExecutionId> {
        self.command(|reply| Command::ContinueAll(None, reply))
            .await
    }

    pub async fn continue_from(
        &self,
        observed: (MemberNumber, crate::StopId),
    ) -> Result<GroupExecutionId> {
        self.command(|reply| Command::ContinueAll(Some(observed), reply))
            .await
    }

    #[must_use]
    pub const fn stops(&self) -> StopScope {
        self.stops
    }

    pub async fn resume_all(
        &self,
        observed: Option<(MemberNumber, crate::StopId)>,
    ) -> Result<GroupExecutionId> {
        self.command(|reply| Command::ResumeAll(observed, reply))
            .await
    }

    pub async fn pause_all(&self) -> Result<Option<GroupExecutionId>> {
        self.command(Command::PauseAll).await
    }

    #[must_use]
    pub fn group_breakpoint(&self, number: MemberNumber, id: BreakpointId) -> Option<BreakpointId> {
        if number == 1 {
            return Some(id);
        }

        self.shared
            .copies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(number, id))
            .copied()
    }

    pub async fn detach(&self, number: MemberNumber) -> Result<()> {
        self.command(|reply| Command::Detach(number, reply)).await
    }

    async fn command<T>(
        &self,
        command: impl FnOnce(oneshot::Sender<Result<T>>) -> Command,
    ) -> Result<T> {
        let (reply, answer) = oneshot::channel();
        self.commands
            .send(command(reply))
            .map_err(|_| Error::RequestCancelled)?;
        answer.await.map_err(|_| Error::RequestCancelled)?
    }
}

const ATTACH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

async fn attach_seen(
    events: &mut broadcast::Receiver<GroupEvent>,
    shared: &Shared,
    timeout: std::time::Duration,
) -> Result<()> {
    let ended = || Error::AttachFailed("its process ended before it stopped".into());
    let seen = async {
        loop {
            match events.recv().await {
                Ok(GroupEvent::GroupStopped { .. }) => return Ok(()),
                Ok(GroupEvent::GroupExited | GroupEvent::MemberLost { .. }) => return Err(ended()),
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let root = shared
                        .members
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .first()
                        .map(|root| root.state.clone());
                    match root {
                        Some(MemberState::Stopped(_)) => return Ok(()),
                        Some(MemberState::Exited(_) | MemberState::Lost) => return Err(ended()),
                        _ => {}
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return Err(Error::RequestCancelled),
            }
        }
    };
    tokio::time::timeout(timeout, seen)
        .await
        .unwrap_or_else(|_| {
            Err(Error::AttachFailed(
                "the group did not see its process stop".into(),
            ))
        })
}

struct Live {
    debugger: Debugger,
    handle: DebuggerHandle,
    process: Option<ProcessId>,

    seen: Option<crate::StopId>,

    resynced: u64,

    mirrored: BTreeMap<BreakpointId, (BreakpointId, Settings)>,
    run: Run,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Run {
    Stopped,
    Running,

    Gone,
}

#[derive(Clone, PartialEq, Eq)]
struct Settings {
    enabled: bool,
    temporary: bool,
    condition: Option<crate::Condition>,
    hit_condition: Option<crate::HitCondition>,
    log_message: Option<crate::LogMessage>,
}

impl Settings {
    fn of(breakpoint: &Breakpoint) -> Self {
        Self {
            enabled: breakpoint.enabled,
            temporary: breakpoint.temporary,
            condition: breakpoint.condition.clone(),
            hit_condition: breakpoint.hit_condition,
            log_message: breakpoint.log_message.clone(),
        }
    }
}

#[derive(Debug)]
enum Phase {
    Running,

    Stopping {
        first: Option<MemberStop>,
        waiting: BTreeSet<MemberNumber>,
        paused: Vec<(MemberNumber, crate::StopId)>,
        was_stopped: bool,
    },
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MemberStop {
    member: MemberNumber,
    stop: crate::StopId,
    reason: StopReason,
}

/// Coordinates group-wide stop barriers and defers incoming commands while
/// peer members are still pausing.
///
/// Under [`StopScope::Process`], member stops are reported immediately; under
/// [`StopScope::Group`], the first stop transitions to `Phase::Stopping` until
/// every other live member has paused.
#[derive(Debug)]
struct Stops<C> {
    scope: StopScope,
    phase: Phase,

    pending: VecDeque<MemberStop>,

    deferred: Vec<C>,
}

#[derive(Debug, PartialEq, Eq)]
enum StopAction {
    Report(MemberStop),

    PauseOthers(MemberStop),
}

impl<C> Stops<C> {
    const fn new(scope: StopScope) -> Self {
        Self {
            scope,
            phase: Phase::Running,
            pending: VecDeque::new(),
            deferred: Vec::new(),
        }
    }

    const fn is_running(&self) -> bool {
        matches!(self.phase, Phase::Running)
    }

    const fn is_stopping(&self) -> bool {
        matches!(self.phase, Phase::Stopping { .. })
    }

    fn stopped(&mut self, stop: MemberStop) -> Option<StopAction> {
        if self.scope == StopScope::Process {
            let _ = self.paused(stop.member, Some(stop.clone()));
            return Some(StopAction::Report(stop));
        }

        match &mut self.phase {
            Phase::Running => Some(StopAction::PauseOthers(stop)),
            Phase::Stopping { .. } => self.paused(stop.member, Some(stop)).map(StopAction::Report),

            Phase::Stopped => Some(StopAction::Report(stop)),
        }
    }

    fn pause_all(
        &mut self,
        first: Option<MemberStop>,
        waiting: BTreeSet<MemberNumber>,
    ) -> Option<MemberStop> {
        if let Phase::Stopping {
            waiting: awaited, ..
        } = &mut self.phase
        {
            debug_assert!(
                first.is_none(),
                "member {first:?}'s stop began a group stop inside another"
            );
            awaited.extend(waiting);
            return self.paused(0, None);
        }

        self.phase = Phase::Stopping {
            paused: first
                .as_ref()
                .map(|first| (first.member, first.stop))
                .into_iter()
                .collect(),
            first,
            waiting,
            was_stopped: matches!(self.phase, Phase::Stopped),
        };
        self.paused(0, None)
    }

    fn continued(&mut self, number: MemberNumber) {
        match &mut self.phase {
            Phase::Stopped if self.scope == StopScope::Process => self.phase = Phase::Running,
            Phase::Stopping { first, paused, .. } => {
                paused.retain(|(member, _)| *member != number);
                if first.as_ref().is_some_and(|first| first.member == number) {
                    *first = self
                        .pending
                        .iter()
                        .position(|stop| paused.contains(&(stop.member, stop.stop)))
                        .and_then(|next| self.pending.remove(next));
                }
            }
            Phase::Running | Phase::Stopped => {}
        }
    }

    fn paused(&mut self, number: MemberNumber, stop: Option<MemberStop>) -> Option<MemberStop> {
        if stop.is_none() {
            self.pending.retain(|waiting| waiting.member != number);
        }

        let Phase::Stopping {
            first,
            waiting,
            paused,
            was_stopped,
        } = &mut self.phase
        else {
            return None;
        };

        waiting.remove(&number);
        if let Some(stop) = stop {
            paused.push((stop.member, stop.stop));

            if self.scope == StopScope::Group && stop.reason != StopReason::Pause {
                if first.is_none() {
                    *first = Some(stop);
                } else {
                    self.pending.push_back(stop);
                }
            }
        }

        if !waiting.is_empty() {
            return None;
        }

        let stop = first.take().or_else(|| {
            paused.first().map(|&(member, stop)| MemberStop {
                member,
                stop,
                reason: StopReason::Pause,
            })
        });
        self.phase = if stop.is_some() || *was_stopped {
            Phase::Stopped
        } else {
            Phase::Running
        };

        if self.scope == StopScope::Process {
            return None;
        }

        stop
    }

    fn defer(&mut self, command: C) -> Option<C> {
        if self.is_stopping() {
            self.deferred.push(command);
            return None;
        }

        Some(command)
    }

    fn take_deferred(&mut self) -> Vec<C> {
        if self.is_stopping() {
            return Vec::new();
        }

        std::mem::take(&mut self.deferred)
    }

    fn awaits(&self, number: MemberNumber) -> bool {
        matches!(&self.phase, Phase::Stopping { waiting, .. } if waiting.contains(&number))
    }

    fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    fn pending_members(&self) -> BTreeSet<MemberNumber> {
        self.pending.iter().map(|stop| stop.member).collect()
    }

    fn discard_pending(&mut self) {
        self.pending.clear();
    }

    fn continue_all(&mut self, current: impl Fn(&MemberStop) -> bool) -> Option<MemberStop> {
        while let Some(stop) = self.pending.pop_front() {
            if current(&stop) {
                self.phase = Phase::Stopped;
                return Some(stop);
            }
        }

        self.phase = Phase::Running;
        None
    }
}

mod driver;
use driver::Driver;

#[cfg(test)]
mod driver_model;

#[cfg(test)]
mod stops_model;

#[cfg(test)]
mod tests;
