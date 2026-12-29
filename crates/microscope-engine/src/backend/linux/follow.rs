//! Linux `ptrace` multi-process `Group` and lightweight `Watcher` built on
//! top of [`crate::group::following`].

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Context;

use tokio::sync::{broadcast, mpsc, oneshot, watch};

use super::native::LinuxPtrace;
use super::tracer::{HostContext, Hosted, Hosting};
use super::{ControllerJoin, linux_pid};
use crate::backend::{ControllerChannels, ControllerMessage, Executable};
use crate::control::{Controller, Start};
use crate::debug_info::{DebugFileSearch, DebugInfo};
use crate::group::following::{
    Capacity, Decision, Following, GroupNotice, HandoverSink, Joined, Membership, Started,
    Transfer, join_group,
};
use crate::target::events::{EVENT_CLONE, EVENT_EXEC, EVENT_FORK, EVENT_VFORK, WaitEvent};
use crate::target::signals::Signal;
use crate::target::traits::ControlOps as _;
use crate::{ProcessId, ThreadId};

pub(super) enum Handover {
    Fork(Transfer),
    Exec {
        pid: ProcessId,
        parent: Option<ProcessId>,
        launched: bool,
        status: WaitEvent,
    },
    Demote {
        pid: ProcessId,
        parent: Option<ProcessId>,
        launched: bool,
        program: PathBuf,
    },
}

#[derive(Default)]
pub(super) struct HandoverQueue(Mutex<VecDeque<Handover>>);

impl HandoverQueue {
    pub(super) fn push(&self, handover: Handover) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(handover);
    }

    pub(super) fn take(&self) -> Option<Handover> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
    }
}

impl HandoverSink for HandoverQueue {
    fn transfer(&self, transfer: Transfer) {
        self.push(Handover::Fork(transfer));
    }

    fn demote(&self, pid: ProcessId, parent: Option<ProcessId>, launched: bool, program: PathBuf) {
        self.push(Handover::Demote {
            pid,
            parent,
            launched,
            program,
        });
    }
}

fn running_program(pid: ProcessId) -> Option<(PathBuf, u64)> {
    use std::os::unix::fs::MetadataExt as _;

    let link = format!("/proc/{}/exe", pid.get());
    let path = std::fs::read_link(&link).ok()?;
    let inode = std::fs::metadata(&link).ok()?.ino();
    Some((path, inode))
}

pub(super) struct GroupSetup {
    pub(super) following: Arc<Following>,
    pub(super) handovers: Arc<HandoverQueue>,
    pub(super) notices: mpsc::UnboundedSender<GroupNotice>,
    pub(super) capacity: Capacity,
    pub(super) debug_files: DebugFileSearch,
}

pub(super) type NewMember = (Box<dyn Hosted>, oneshot::Sender<std::thread::Result<()>>);

pub(super) struct Group {
    setup: GroupSetup,
    watcher: Watcher,
}

impl Group {
    pub(super) fn new(setup: GroupSetup, host: &HostContext<'_>) -> Self {
        let (sender, messages) = mpsc::channel(WATCHER_CAPACITY);
        let membership = host.membership(sender);
        Self {
            watcher: Watcher {
                ptrace: LinuxPtrace::hosted(membership),
                messages,
                pending: VecDeque::new(),
                processes: BTreeMap::new(),
                threads: BTreeMap::new(),
                fresh: Vec::new(),
                following: Arc::clone(&setup.following),
                handovers: Arc::clone(&setup.handovers),
                notices: setup.notices.clone(),
                closing: false,
            },
            setup,
        }
    }

    pub(super) fn serve(&mut self, host: &HostContext<'_>) -> (Vec<NewMember>, bool) {
        let mut served = self.watcher.serve();
        let mut members = Vec::new();

        while let Some(handover) = self.setup.handovers.take() {
            served = true;
            if let Some(member) = self.hand_over(handover, host) {
                members.push(member);
            }
        }

        (members, served)
    }

    pub(super) fn poll(&mut self, context: &mut Context<'_>) -> bool {
        self.watcher.poll(context)
    }

    pub(super) fn close(&mut self) -> bool {
        self.watcher.close();
        self.watcher.processes.is_empty()
    }

    fn hand_over(&mut self, handover: Handover, host: &HostContext<'_>) -> Option<NewMember> {
        match handover {
            Handover::Fork(transfer) if transfer.vfork || self.watcher.closing => {
                self.watcher.watch(
                    transfer.child,
                    Some(transfer.parent),
                    transfer.launched,
                    None,
                );
                None
            }
            Handover::Fork(Transfer {
                child,
                parent,
                program,
                launched,
                ..
            }) => {
                if let Some((executable, debug_info)) = program {
                    return Some(
                        self.adopt_fork(host, child, parent, launched, executable, debug_info),
                    );
                }

                self.watcher.watch(child, Some(parent), launched, None);
                None
            }
            Handover::Exec {
                pid,
                parent,
                launched,
                status,
            } => self.adopt_exec(host, pid, parent, launched, status),
            Handover::Demote {
                pid,
                parent,
                launched,
                program,
            } => {
                self.watcher.watch(pid, parent, launched, Some(program));
                None
            }
        }
    }

    fn adopt_fork(
        &self,
        host: &HostContext<'_>,
        pid: ProcessId,
        parent: ProcessId,
        launched: bool,
        executable: Executable,
        debug_info: DebugInfo,
    ) -> NewMember {
        let (reply, started) = oneshot::channel();
        self.member(
            host,
            executable,
            debug_info,
            (pid, Some(parent), None),
            |controller| {
                crate::control::lifecycle::start(
                    controller,
                    Start::Adopt {
                        pid,
                        launched,
                        reply,
                    },
                );
            },
            Started::Fork(started),
        )
    }

    fn adopt_exec(
        &mut self,
        host: &HostContext<'_>,
        pid: ProcessId,
        parent: Option<ProcessId>,
        launched: bool,
        status: WaitEvent,
    ) -> Option<NewMember> {
        let program = crate::backend::process_executable_source(pid).and_then(|mut source| {
            source.debug_files = self.setup.debug_files.clone();
            let debug_info = crate::debug_info::load_program(
                &source.display_path,
                &source.data,
                &source.debug_files,
            )?;
            Ok((source.described(), debug_info))
        });

        let (executable, debug_info) = match program {
            Ok(program) => program,
            Err(error) => {
                let program = running_program(pid)
                    .map(|(path, _)| path)
                    .unwrap_or_default();
                let _ = self.setup.notices.send(GroupNotice::Unfollowed {
                    process: pid,
                    program,
                    reason: error.to_string(),
                });
                self.watcher.watch(pid, parent, launched, None);
                return None;
            }
        };

        let executed = Some(executable.display_path.to_path_buf());
        let (reply, started) = oneshot::channel();
        Some(self.member(
            host,
            executable,
            debug_info,
            (pid, parent, executed),
            |controller| {
                crate::control::lifecycle::start(
                    controller,
                    Start::AdoptExec {
                        pid,
                        launched,
                        reply,
                    },
                );
                let _ = controller
                    .message_sender
                    .try_send(ControllerMessage::Wait(status));
            },
            Started::Exec(started),
        ))
    }

    fn member(
        &self,
        host: &HostContext<'_>,
        executable: Executable,
        debug_info: DebugInfo,
        (pid, parent, executed): (ProcessId, Option<ProcessId>, Option<PathBuf>),
        start: impl FnOnce(&mut Controller<super::HostedEdge>),
        started: Started,
    ) -> NewMember {
        let (requests, receiver) = mpsc::channel(self.setup.capacity.requests);
        let (events, _) = broadcast::channel(self.setup.capacity.events);
        let program = watch::Sender::new(Arc::clone(&debug_info.image));
        let current = program.subscribe();
        let launched = Arc::clone(&executable.launch_path);
        let mut controller = super::hosted_controller(
            host,
            executable,
            debug_info,
            ControllerChannels {
                sender: requests.clone(),
                receiver,
                events: events.clone().into(),
            },
            program,
        );
        join_group(
            &mut controller,
            Membership {
                following: Arc::clone(&self.setup.following),
                root: false,
                parent,
                settings_taken: 0,
            },
        );
        start(&mut controller);

        let (ended, ended_receiver) = oneshot::channel();
        let _ = self.setup.notices.send(GroupNotice::Joined(Joined {
            process: pid,
            parent,
            executed,
            requests,
            events,
            program: current,
            launched,
            controller: ControllerJoin::Hosted(Hosting::member(ended_receiver)),
            started,
        }));

        (Box::new(controller), ended)
    }
}

const WATCHER_CAPACITY: usize = 256;

struct Watched {
    parent: Option<ProcessId>,
    launched: bool,
}

/// Lightly traces non-debugged descendant processes (such as shells or vfork
/// children) so `exec` into a target program can still be promoted to a full session.
struct Watcher {
    ptrace: LinuxPtrace,
    messages: mpsc::Receiver<ControllerMessage>,
    pending: VecDeque<ControllerMessage>,
    processes: BTreeMap<ProcessId, Watched>,
    threads: BTreeMap<ThreadId, ProcessId>,
    fresh: Vec<ThreadId>,
    following: Arc<Following>,
    handovers: Arc<HandoverQueue>,
    notices: mpsc::UnboundedSender<GroupNotice>,
    closing: bool,
}

impl Watcher {
    fn watch(
        &mut self,
        pid: ProcessId,
        parent: Option<ProcessId>,
        launched: bool,
        program: Option<PathBuf>,
    ) {
        let tid = ThreadId::new(pid.get());
        self.processes.insert(pid, Watched { parent, launched });
        self.threads.insert(tid, pid);
        if let Ok(raw) = linux_pid(pid) {
            self.ptrace.route_here(raw);
        }

        if let Some(program) = program {
            let _ = self.notices.send(GroupNotice::Watched {
                process: pid,
                parent,
                program,
            });
        }

        if self.closing {
            self.end(pid);
        } else {
            self.resume(tid, None);
        }
    }

    fn serve(&mut self) -> bool {
        let mut served = false;
        while let Some(message) = self
            .pending
            .pop_front()
            .or_else(|| self.messages.try_recv().ok())
        {
            served = true;
            match message {
                ControllerMessage::Wait(status) => self.handle(status),
                ControllerMessage::Request(_)
                | ControllerMessage::AgentTimeout
                | ControllerMessage::Inspector(_) => {}
            }
        }

        served
    }

    fn poll(&mut self, context: &mut Context<'_>) -> bool {
        match self.messages.poll_recv(context) {
            std::task::Poll::Ready(Some(message)) => {
                self.pending.push_back(message);
                true
            }
            std::task::Poll::Ready(None) | std::task::Poll::Pending => false,
        }
    }

    fn close(&mut self) {
        if self.closing {
            return;
        }

        self.closing = true;
        let processes = self.processes.keys().copied().collect::<Vec<_>>();
        for pid in processes {
            self.end(pid);
        }
    }

    fn end(&self, process: ProcessId) {
        if self
            .processes
            .get(&process)
            .is_some_and(|watched| watched.launched)
        {
            let _ = self.ptrace.kill(process, Signal::SIGKILL);
            return;
        }

        for (&thread, &group) in &self.threads {
            if group == process {
                let _ = self.ptrace.interrupt(thread);
            }
        }
    }

    fn handle(&mut self, status: WaitEvent) {
        let tid = status.pid();
        let process = self.process_of(tid);

        match status {
            WaitEvent::Exited(..) | WaitEvent::Signaled(..) => self.forget(tid, process),
            WaitEvent::Continued(_) | WaitEvent::ThreadDiscovered(_) => {}
            WaitEvent::PtraceEvent(_, _, EVENT_EXEC) => self.executed(tid),
            WaitEvent::PtraceEvent(_, _, event @ (EVENT_FORK | EVENT_VFORK | EVENT_CLONE)) => {
                if let Ok(child) = self.ptrace.event_message(tid)
                    && let Ok(child) = u64::try_from(child)
                {
                    let child_tid = ThreadId::new(child);
                    if event == EVENT_CLONE {
                        self.note_new(child_tid, process, None);
                    } else {
                        self.note_new(child_tid, ProcessId::new(child), Some(process));
                    }
                }
                self.resume(tid, None);
            }
            WaitEvent::PtraceEvent(..) | WaitEvent::PtraceSyscall(_) => self.resume(tid, None),
            WaitEvent::Stopped(_, signal) => {
                let first = signal == Signal::SIGSTOP && self.first_stop(tid);
                self.resume(tid, (!first).then_some(signal));
            }
        }
    }

    fn process_of(&mut self, tid: ThreadId) -> ProcessId {
        if let Some(process) = self.threads.get(&tid) {
            return *process;
        }

        let status = super::proc_status::read_path(format!("/proc/{}/status", tid.get())).ok();
        let field = |read: fn(&[u8]) -> Option<u32>| {
            status
                .as_deref()
                .and_then(read)
                .map(|value| ProcessId::new(u64::from(value)))
        };
        let process = field(super::proc_status::tgid).unwrap_or_else(|| ProcessId::new(tid.get()));
        let parent = field(super::proc_status::parent_pid);
        self.note_new(tid, process, parent.filter(|_| process.get() == tid.get()));
        process
    }

    fn note_new(&mut self, tid: ThreadId, process: ProcessId, parent: Option<ProcessId>) {
        if self.threads.contains_key(&tid) {
            return;
        }

        if process.get() == tid.get() {
            let launched = parent
                .and_then(|parent| self.processes.get(&parent))
                .is_none_or(|watched| watched.launched);
            self.processes.insert(process, Watched { parent, launched });
        }
        self.threads.insert(tid, process);
        self.fresh.push(tid);
    }

    fn first_stop(&mut self, tid: ThreadId) -> bool {
        let Some(index) = self.fresh.iter().position(|fresh| *fresh == tid) else {
            return false;
        };

        self.fresh.swap_remove(index);
        true
    }

    fn forget(&mut self, tid: ThreadId, process: ProcessId) {
        self.threads.remove(&tid);
        if !self.threads.values().any(|group| *group == process) {
            self.processes.remove(&process);
        }
    }

    fn executed(&mut self, tid: ThreadId) {
        let process = self.process_of(tid);
        let new_pid = ProcessId::new(tid.get());
        self.threads.retain(|_, group| *group != process);
        self.threads.insert(tid, new_pid);
        let watched = self.processes.remove(&process).unwrap_or(Watched {
            parent: None,
            launched: true,
        });

        let program = running_program(new_pid);
        let decision = program.as_ref().map_or(Decision::Watch, |(path, inode)| {
            self.following.policy.decide(path, Some(*inode))
        });

        if decision == Decision::Debug && !self.closing {
            self.threads.remove(&tid);
            self.handovers.push(Handover::Exec {
                pid: new_pid,
                parent: watched.parent,
                launched: watched.launched,
                status: WaitEvent::PtraceEvent(tid, Signal::SIGTRAP, EVENT_EXEC),
            });
            return;
        }

        let parent = watched.parent;
        self.processes.insert(new_pid, watched);
        if let Some((program, _)) = program {
            let _ = self.notices.send(GroupNotice::Watched {
                process: new_pid,
                parent,
                program,
            });
        }
        self.resume(tid, None);
    }

    fn resume(&mut self, tid: ThreadId, signal: Option<Signal>) {
        if self.closing {
            let process = self.process_of(tid);
            if self
                .processes
                .get(&process)
                .is_some_and(|watched| watched.launched)
            {
                let _ = self.ptrace.kill(process, Signal::SIGKILL);
                let _ = self.ptrace.continue_execution(tid, None);
            } else {
                let _ = self.ptrace.detach(tid, signal);
                self.forget(tid, process);
            }
            return;
        }

        let _ = self.ptrace.continue_execution(tid, signal);
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::group::following::{Decision, Policy};
    use crate::{FollowMode, FollowPolicy};

    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs")
            .join(name)
    }

    fn inode(path: &Path) -> Option<u64> {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(path).ok().map(|meta| meta.ino())
    }

    #[test]
    fn the_policy_debugs_the_launched_program_runtimes_and_named_programs() {
        let launched = fixture("process-tree");
        let other = fixture("exec-target");
        let go = fixture("callers-go");
        let policy = |mode, programs: &[&str]| Policy {
            policy: FollowPolicy {
                mode,
                programs: programs.iter().map(|name| (*name).to_owned()).collect(),
                ..FollowPolicy::default()
            },
            launched: inode(&launched),
        };
        let decide = |policy: &Policy, path: &Path| policy.decide(path, inode(path));

        let auto = policy(FollowMode::Auto, &[]);
        assert_eq!(decide(&auto, &launched), Decision::Debug);
        assert_eq!(decide(&auto, &go), Decision::Debug);
        assert_eq!(decide(&auto, &other), Decision::Watch);

        let named = policy(FollowMode::Auto, &["exec-*"]);
        assert_eq!(decide(&named, &other), Decision::Debug);

        assert_eq!(
            decide(&policy(FollowMode::All, &[]), &other),
            Decision::Debug
        );
        let none = policy(FollowMode::None, &["exec-*"]);
        assert_eq!(decide(&none, &launched), Decision::Watch);
        assert_eq!(decide(&none, &other), Decision::Watch);
    }
}
