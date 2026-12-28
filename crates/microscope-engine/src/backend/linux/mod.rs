//! Linux `x86_64` `ptrace`, `/proc`, `perf`, and `eBPF` backend.

use std::sync::Arc;
use std::thread::JoinHandle;

use nix::unistd::Pid;
use tokio::sync::watch;

use crate::backend::{ControllerChannels, ControllerMessage, Executable};
use crate::control::{Controller, SessionLease};
use crate::debug_info::DebugInfo;
use crate::group::following as group_following;
use crate::target::errno::TargetErrno;
use crate::target::traits::LiveTraceOps;
use crate::{ModuleImage, ProcessId, Result, ThreadId};

mod agent_files;
pub(crate) mod arch;
pub mod bpf;
mod follow;
mod host;
pub(crate) mod modules;
pub(crate) mod native;
pub mod perf;
mod proc_status;
mod process_names;
pub(crate) mod signals;
mod sys;
pub mod syscalls;
pub(crate) mod tls;
mod tracer;
mod wait_hub;

pub(crate) use super::reaped;
pub(crate) use host::process_exe_link;
pub use host::{
    ProcessAccessTable, ProcessHandle, WakeSignal, current_thread_id,
    debugger_entitlement_remediation, descendant_pids, hardware_cycles_error_detail,
    host_cpu_model, in_system_cache, jit_identify, list_attachable_processes, listening_tcp_ports,
    live_process_threads, load_system_cached_module, loopback_listeners,
    loopback_port_occupied_by_other, monotonic_ns, open_in_sysroot, open_regular_path,
    open_sysroot, os_product_version, own_vdso, pid_namespace_id, poll_socket_and_wake,
    process_began_by, process_cmdline, process_cpu, process_environ, process_executable_path,
    process_path, set_tcp_quickack, thread_cpu,
};
#[cfg(test)]
pub use host::{bind_unlistening_tcp_socket, has_thread_named};
pub use proc_status::{Asleep, ThreadFiles};
pub use process_names::processes_named;
pub use tls::RunningTls;

const CONTROLLER_THREAD_NAME: &str = "microscope-linux";
const WAITER_THREAD_NAME: &str = "microscope-waitpid";

pub(crate) const fn errno_from_nix(error: nix::errno::Errno) -> TargetErrno {
    match error {
        nix::errno::Errno::EPERM => TargetErrno::EPERM,
        nix::errno::Errno::ESRCH => TargetErrno::ESRCH,
        nix::errno::Errno::EIO => TargetErrno::EIO,
        nix::errno::Errno::EAGAIN => TargetErrno::EAGAIN,
        nix::errno::Errno::EACCES => TargetErrno::EACCES,
        nix::errno::Errno::EFAULT => TargetErrno::EFAULT,
        nix::errno::Errno::EINVAL => TargetErrno::EINVAL,
        nix::errno::Errno::ECHILD => TargetErrno::ECHILD,
        nix::errno::Errno::ENOSPC => TargetErrno::ENOSPC,
        other => TargetErrno::Other(other as i32),
    }
}

pub(crate) fn linux_pid(process: ProcessId) -> Result<Pid> {
    i32::try_from(process.get())
        .ok()
        .filter(|pid| *pid > 0)
        .map(Pid::from_raw)
        .ok_or(crate::Error::InvalidProcessId(process.get()))
}

pub(crate) fn linux_tid(thread: ThreadId) -> Result<Pid> {
    i32::try_from(thread.get())
        .ok()
        .filter(|tid| *tid > 0)
        .map(Pid::from_raw)
        .ok_or(crate::Error::UnknownThread(thread))
}

pub(crate) fn process_id(pid: Pid) -> ProcessId {
    ProcessId::new(u64::from(pid.as_raw().unsigned_abs()))
}

pub(crate) fn thread_id(pid: Pid) -> ThreadId {
    ThreadId::new(u64::from(pid.as_raw().unsigned_abs()))
}

pub fn clear_ambient_caps_on_exec(command: &mut std::process::Command) {
    sys::before_exec(command, sys::BeforeExec::default());
}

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

pub fn running_thread_pointers(pid: u32) -> std::result::Result<Vec<(u64, u64)>, String> {
    let pid = i32::try_from(pid).map_err(|_| format!("process {pid} has no Linux id"))?;
    tls::running_thread_pointers(Pid::from_raw(pid))
}

#[must_use]
pub fn thread_start_time(process: crate::model::Pid, thread: crate::model::Tid) -> Option<u64> {
    proc_status::thread_start_time(process, thread)
}

#[must_use]
pub fn process_exited(process: crate::model::Pid) -> bool {
    proc_status::process_exited(process)
}

#[must_use]
pub fn process_cwd(pid: u32) -> Option<std::path::PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[must_use]
pub fn process_start_time(process: i32) -> Option<u64> {
    proc_status::process_start_time(process)
}

#[must_use]
pub fn target_thread_ids(
    process: u32,
    threads: &[crate::ThreadId],
) -> Vec<(crate::ThreadId, crate::runtime_model::TargetThreadId)> {
    let raw: Vec<u32> = threads
        .iter()
        .filter_map(|thread| u32::try_from(thread.get()).ok())
        .collect();
    proc_status::target_thread_ids(process, &raw)
        .into_iter()
        .map(|(tid, target)| (crate::ThreadId::new(u64::from(tid)), target))
        .collect()
}

#[must_use]
pub fn target_thread_id(process: u32, thread: u64) -> Option<crate::runtime_model::TargetThreadId> {
    proc_status::target_thread_id(process, u32::try_from(thread).ok()?)
}

#[must_use]
pub fn capture_thread_id(_process: u32, thread: crate::ThreadId) -> Option<u32> {
    u32::try_from(thread.get()).ok()
}

pub fn mapped_kernel_thread_id(host: crate::ThreadId) -> std::result::Result<u32, String> {
    i32::try_from(host.get())
        .ok()
        .filter(|id| *id > 0)
        .map(i32::cast_unsigned)
        .ok_or_else(|| format!("debugger thread {host} is outside Linux's TID range"))
}

#[must_use]
pub fn live_memory_pid(process: u32, thread: u64) -> u32 {
    u32::try_from(thread).unwrap_or(process)
}

#[must_use]
pub fn attached_process_threads(
    pid: u32,
) -> (Option<String>, Vec<(crate::model::Tid, Option<String>)>) {
    let read_comm = |path: String| {
        std::fs::read_to_string(path)
            .ok()
            .map(|name| name.trim_end().to_owned())
            .filter(|name| !name.is_empty())
    };
    let proc_name = read_comm(format!("/proc/{pid}/comm"));
    let mut threads = Vec::new();
    if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
        let mut tids: Vec<crate::model::Tid> = tasks
            .filter_map(|task| task.ok()?.file_name().to_str()?.parse().ok())
            .map(crate::model::Tid::new)
            .collect();
        tids.sort_unstable();
        for tid in tids {
            let tname = read_comm(format!("/proc/{pid}/task/{tid}/comm"));
            threads.push((tid, tname));
        }
    }
    (proc_name, threads)
}

#[must_use]
pub fn mapped_executable_paths(pid: u32) -> Vec<std::path::PathBuf> {
    let Ok(bytes) = modules::read_proc_maps_bytes(pid) else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    for entry in
        crate::process_atlas::maps::parse_maps_lines(&bytes).filter_map(std::result::Result::ok)
    {
        if !entry.executable {
            continue;
        }
        let Ok(path) = std::str::from_utf8(entry.path) else {
            continue;
        };
        if path.starts_with('/')
            && !path.ends_with(" (deleted)")
            && let Ok(canonical) = std::fs::canonicalize(path)
        {
            seen.insert(canonical);
        }
    }
    seen.into_iter().collect()
}

pub fn with_system_cached_object<T>(
    _path: &str,
    _f: impl FnOnce(&object::File<'_>) -> T,
) -> Option<T> {
    None
}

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

pub(super) type HostedEdge = native::LinuxPtrace;

fn hosted_controller(
    host: &tracer::HostContext<'_>,
    executable: Executable,
    debug_info: DebugInfo,
    channels: ControllerChannels,
    program: watch::Sender<Arc<ModuleImage>>,
) -> Controller<native::LinuxPtrace> {
    record!("started for {}", executable.display_path.display());
    let membership = host.membership(channels.sender.clone());
    let ptrace = native::LinuxPtrace::hosted(membership);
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
    pub notices: tokio::sync::mpsc::UnboundedReceiver<group_following::GroupNotice>,
}

impl GroupBackend {
    pub fn join(mut self) -> Result<()> {
        drop(self.tracer.take());
        self.thread.take().map_or(Ok(()), |thread| {
            thread
                .join()
                .map_err(|_| crate::Error::BackendThreadPanicked)
        })
    }
}

pub fn spawn_group(
    executable: Executable,
    debug_info: DebugInfo,
    channels: ControllerChannels,
    policy: crate::FollowPolicy,
    capacity: group_following::Capacity,
) -> Result<(
    watch::Receiver<Arc<ModuleImage>>,
    ControllerJoin,
    GroupBackend,
)> {
    let program = watch::Sender::new(Arc::clone(&debug_info.image));
    let current = program.subscribe();
    let follows = policy.mode != crate::FollowMode::None;
    let handovers = Arc::new(follow::HandoverQueue::default());
    let following = Arc::new(group_following::Following::new(
        group_following::Policy {
            policy,
            launched: Some(executable.identity.inode),
        },
        Some(Arc::clone(&handovers) as _),
    ));
    let (notices, received) = tokio::sync::mpsc::unbounded_channel();
    let (tracer, thread) = tracer::Tracer::start(Some(follow::GroupSetup {
        following: Arc::clone(&following),
        handovers,
        notices,
        capacity,
        debug_files: executable.debug_files.clone(),
    }))?;

    let ended = tracer.host(Box::new(move |host| {
        let mut controller = hosted_controller(host, executable, debug_info, channels, program);
        if follows {
            group_following::join_group(
                &mut controller,
                group_following::Membership {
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
    pub fn join(self) -> Result<()> {
        match self {
            Self::Thread(thread) => thread
                .join()
                .map_err(|_| crate::Error::BackendThreadPanicked),
            Self::Hosted(hosting) => hosting.join(),
        }
    }
}

impl<P: LiveTraceOps> tracer::Hosted for Controller<P> {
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
        Self::release_after_panic(self);
    }
}
