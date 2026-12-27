//! Native macOS multi-process [`MacosGroupHub`] connecting `libmicroscope_preload.dylib`
//! `posix_spawn` child handoffs into the shared OS-neutral `ProcessGroup`
//! (`crate::group::following`).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::backend::{ControllerChannels, ControllerJoin, ControllerMessage};
use crate::control::{Controller, SessionLease, Start};
use crate::debug_info::DebugFileSearch;
use crate::group::following::{
    Capacity, Decision, Following, GroupNotice, Joined, Membership, Started, join_group,
};
use crate::target::events::{EVENT_EXEC, WaitEvent};
use crate::target::signals::Signal;
use crate::{Error, ProcessId, Result};

use super::debug::MacosDebugBackend;
use super::debug_handler::{
    ProcessState, cleanup_unfollowed_fork_child, deliver_exec_handoff,
    restore_traps_in_forked_child,
};
use super::sys::{self, ReceiveRight, SendOnceRight, SendRight};
use super::task::MacosTask;
use super::wire::{PreloadHandoff, encode_preload_go_ahead};

/// Shared multi-process coordinator for a macOS `ProcessGroup`.
///
/// All descendants spawned via `posix_spawn`, `fork`, or `fork+exec` inherit
/// `DYLD_INSERT_LIBRARIES` and `MICROSCOPE_PRELOAD_PORT`, looking up
/// `handoff_port` in the user bootstrap namespace.
pub struct MacosGroupHub {
    pub(super) following: Arc<Following>,
    pub(super) notices: mpsc::UnboundedSender<GroupNotice>,
    pub(super) capacity: Capacity,
    pub(super) debug_files: DebugFileSearch,
    pub(super) handoff_port: Arc<ReceiveRight>,
    members: Mutex<BTreeMap<u32, Arc<Mutex<Option<ProcessState>>>>>,
}

impl MacosGroupHub {
    pub fn new(
        following: Arc<Following>,
        notices: mpsc::UnboundedSender<GroupNotice>,
        capacity: Capacity,
        debug_files: DebugFileSearch,
    ) -> Result<Arc<Self>> {
        let handoff_port =
            Arc::new(ReceiveRight::allocate_handoff().map_err(|e| {
                Error::internal(format!("allocate group handoff port failed: {e}"))
            })?);
        Ok(Arc::new(Self {
            following,
            notices,
            capacity,
            debug_files,
            handoff_port,
            members: Mutex::new(BTreeMap::new()),
        }))
    }

    pub(super) fn register_member(&self, pid: u32, state: Arc<Mutex<Option<ProcessState>>>) {
        if let Ok(mut members) = self.members.lock() {
            members.insert(pid, state);
        }
    }

    pub(super) fn unregister_member(&self, pid: u32) {
        if let Ok(mut members) = self.members.lock() {
            members.remove(&pid);
        }
    }

    fn member_state(&self, pid: u32) -> Option<Arc<Mutex<Option<ProcessState>>>> {
        self.members.lock().ok()?.get(&pid).cloned()
    }

    fn parent_installed_traps(&self, ppid: u32) -> BTreeMap<u64, [u8; 4]> {
        self.member_state(ppid)
            .and_then(|state| {
                state
                    .lock()
                    .ok()
                    .and_then(|g| g.as_ref().map(|s| s.installed_traps.clone()))
            })
            .unwrap_or_default()
    }

    /// Evaluates an incoming child preload handoff against `FollowPolicy` and
    /// either adopts the child as a live `ProcessGroup` member or releases it
    /// immediately to run natively.
    #[expect(
        clippy::too_many_lines,
        reason = "evaluates follow policy, loads Mach-O image, and spawns adopted member controller"
    )]
    pub fn handle_handoff(
        self: &Arc<Self>,
        handoff: PreloadHandoff,
        task_port: SendRight,
        reply_port: Option<SendOnceRight>,
    ) {
        // If `handoff.pid` is already an adopted group member (for example, a
        // `fork()` child that just called `execve()`), route the handoff to
        // that member's `EVENT_EXEC` handler rather than spawning a duplicate.
        if let Some(existing) = self.member_state(handoff.pid) {
            deliver_exec_handoff(&existing, task_port, reply_port);
            return;
        }

        let process = ProcessId::new(u64::from(handoff.pid));
        let parent = (handoff.ppid > 0).then(|| ProcessId::new(u64::from(handoff.ppid)));
        let path = sys::process_path(handoff.pid).unwrap_or_default();
        let inode = fs::metadata(&path).ok().map(|m| m.ino());

        if self.following.policy.decide(&path, inode) != Decision::Debug {
            if handoff.is_fork {
                let traps = self.parent_installed_traps(handoff.ppid);
                cleanup_unfollowed_fork_child(handoff.pid, task_port, &traps);
            }
            let _ = self.notices.send(GroupNotice::Watched {
                process,
                parent,
                program: path,
            });
            release_reply(reply_port);
            return;
        }

        let loaded = crate::backend::executable_source(&path).and_then(|mut source| {
            source.debug_files = self.debug_files.clone();
            let debug_info = crate::debug_info::load_program(
                &source.display_path,
                &source.data,
                &source.debug_files,
            )?;
            Ok((source.described(), debug_info))
        });

        let (executable, debug_info) = match loaded {
            Ok(pair) => pair,
            Err(error) => {
                if handoff.is_fork {
                    let traps = self.parent_installed_traps(handoff.ppid);
                    cleanup_unfollowed_fork_child(handoff.pid, task_port, &traps);
                }
                let _ = self.notices.send(GroupNotice::Unfollowed {
                    process,
                    program: path,
                    reason: error.to_string(),
                });
                release_reply(reply_port);
                return;
            }
        };

        let task = MacosTask::from_handoff(handoff.pid, task_port, reply_port, None);
        if handoff.is_fork {
            let traps = self.parent_installed_traps(handoff.ppid);
            restore_traps_in_forked_child(&task, &traps);
        }
        let (backend, main_tid) =
            match MacosDebugBackend::from_adopted_handoff(task, Some(Arc::clone(self))) {
                Ok(pair) => pair,
                Err(error) => {
                    let _ = self.notices.send(GroupNotice::Unfollowed {
                        process,
                        program: path,
                        reason: error.to_string(),
                    });
                    return;
                }
            };

        let (requests, receiver) = mpsc::channel(self.capacity.requests);
        let (events, _) = broadcast::channel(self.capacity.events);
        let program = watch::Sender::new(Arc::clone(&debug_info.image));
        let current = program.subscribe();
        let launched = Arc::clone(&executable.launch_path);
        let executed = (!handoff.is_fork).then(|| executable.display_path.to_path_buf());
        let following = Arc::clone(&self.following);
        let req_sender = requests.clone();
        let ev_sender = events.clone();
        let is_fork = handoff.is_fork;

        let (started_notice, spawned) = if is_fork {
            let (reply, started) = oneshot::channel();
            let spawned = std::thread::Builder::new()
                .name(format!("microscope-macos-child-{}", handoff.pid))
                .spawn(move || {
                    let mut controller = Controller::new(
                        SessionLease::detached(),
                        executable,
                        debug_info,
                        ControllerChannels {
                            sender: req_sender,
                            receiver,
                            events: ev_sender.into(),
                        },
                        program,
                        backend,
                    );
                    join_group(
                        &mut controller,
                        Membership {
                            following,
                            root: false,
                            parent,
                            settings_taken: 0,
                        },
                    );
                    crate::control::lifecycle::start(
                        &mut controller,
                        Start::Adopt {
                            pid: process,
                            launched: true,
                            reply,
                        },
                    );
                    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        while let Some(message) = controller.next_message(true) {
                            if !controller.handle_message(message) {
                                break;
                            }
                        }
                    }));
                    if run.is_err() {
                        controller.release_after_panic();
                    }
                });
            (Started::Fork(started), spawned)
        } else {
            let (reply, started) = oneshot::channel();
            let spawned =
                std::thread::Builder::new()
                    .name(format!("microscope-macos-child-{}", handoff.pid))
                    .spawn(move || {
                        let mut controller = Controller::new(
                            SessionLease::detached(),
                            executable,
                            debug_info,
                            ControllerChannels {
                                sender: req_sender.clone(),
                                receiver,
                                events: ev_sender.into(),
                            },
                            program,
                            backend,
                        );
                        join_group(
                            &mut controller,
                            Membership {
                                following,
                                root: false,
                                parent,
                                settings_taken: 0,
                            },
                        );
                        crate::control::lifecycle::start(
                            &mut controller,
                            Start::AdoptExec {
                                pid: process,
                                launched: true,
                                reply,
                            },
                        );
                        let _ = req_sender.try_send(ControllerMessage::Wait(
                            WaitEvent::PtraceEvent(main_tid, Signal::SIGTRAP, EVENT_EXEC),
                        ));
                        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            while let Some(message) = controller.next_message(true) {
                                if !controller.handle_message(message) {
                                    break;
                                }
                            }
                        }));
                        if run.is_err() {
                            controller.release_after_panic();
                        }
                    });
            (Started::Exec(started), spawned)
        };

        match spawned {
            Ok(thread) => {
                let _ = self.notices.send(GroupNotice::Joined(Joined {
                    process,
                    parent,
                    executed,
                    requests,
                    events,
                    program: current,
                    launched,
                    controller: ControllerJoin::Thread(thread),
                    started: started_notice,
                }));
            }
            Err(error) => {
                let _ = self.notices.send(GroupNotice::Unfollowed {
                    process,
                    program: PathBuf::from(&*launched),
                    reason: format!("failed to spawn child controller thread: {error}"),
                });
            }
        }
    }
}

fn release_reply(reply_port: Option<SendOnceRight>) {
    if let Some(reply) = reply_port {
        let msg = encode_preload_go_ahead(reply.as_raw());
        if sys::mach_msg_send(&msg).is_ok() {
            let _ = reply.into_raw();
        }
    }
}
