//! macOS arm64 syscall tracing via page-batched `svc #0x80` stub breakpoints
//! and inline `MachExceptionSession` (MIG 2407/2507) instruction emulation.

#![allow(clippy::missing_const_for_fn, clippy::unused_self)]

pub mod handler;
pub mod stubs;

#[cfg(test)]
mod tests;

pub use crate::process_atlas::syscall_stacks as stacks;
pub use crate::target::syscall_sink::Sink;
pub use ptrace::{Finished, Target, TraceOptions, monotonic};

pub mod breakpoints {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    use crate::syscalls::{Loss, ProcessEnd, TraceEvent};

    use super::super::ProcessAccessTable;
    use super::super::exceptions::{
        MachExceptionSession, install_syscall_ports, restore_exception_ports,
    };
    use super::super::sys::{self, ReceiveRight};
    use super::super::task::{MacosTask, classify_pid_refusal};
    use super::handler::{
        BreakerConfig, QueuedEvent, SyscallBreakerHandler, TracedProcess, scan_and_patch_stubs,
        unwind_raw_stack,
    };
    use super::{Finished, Sink, TraceOptions};

    #[derive(Debug, thiserror::Error)]
    pub enum BreakpointError {
        #[error("{0}")]
        Attach(String),
        #[error("{0}")]
        Setup(String),
    }

    struct ActiveTarget {
        pid: u32,
        session: MachExceptionSession,
    }

    fn start_one(
        pid: u32,
        held: bool,
        options: &TraceOptions,
        access_table: &ProcessAccessTable,
        events: mpsc::Sender<QueuedEvent>,
    ) -> Result<(ActiveTarget, u64), BreakpointError> {
        let task = if let Some(live) = access_table.lookup_task(pid) {
            live
        } else {
            let attached = Arc::new(
                MacosTask::attach_pid(pid)
                    .map_err(|_| BreakpointError::Attach(classify_pid_refusal(pid)))?,
            );
            access_table.register_task(&attached);
            attached
        };

        let exc_port = ReceiveRight::allocate()
            .map_err(|e| BreakpointError::Setup(format!("allocate Mach exception port: {e}")))?;
        let exc_send = exc_port
            .make_send_right()
            .map_err(|e| BreakpointError::Setup(format!("make_send_right(exc_port): {e}")))?;

        let saved_ports = install_syscall_ports(&task, &exc_port)
            .map_err(|e| BreakpointError::Setup(e.to_string()))?;

        let pid_i32 =
            i32::try_from(pid).map_err(|_| BreakpointError::Setup(format!("invalid pid {pid}")))?;

        if !held && let Err(err) = sys::ptrace_attachexc(pid_i32) {
            restore_exception_ports(&task, &saved_ports);
            return Err(BreakpointError::Attach(format!(
                "ptrace(PT_ATTACHEXC, {pid}) failed: {err} ({})",
                classify_pid_refusal(pid)
            )));
        }

        // Freeze threads while patching stubs in a live running process.
        let suspend = if held {
            None
        } else {
            match task.suspend() {
                Ok(token) => Some(token),
                Err(err) => {
                    restore_exception_ports(&task, &saved_ports);
                    let _ = sys::ptrace_detach(pid_i32, 0);
                    return Err(BreakpointError::Setup(format!(
                        "task_suspend({pid}) failed: {err}"
                    )));
                }
            }
        };

        let (sites, originals, unmatched) = match scan_and_patch_stubs(&task, &options.calls) {
            Ok(patched) => patched,
            Err(err) => {
                drop(suspend);
                restore_exception_ports(&task, &saved_ports);
                if !held {
                    let _ = sys::ptrace_detach(pid_i32, 0);
                }
                return Err(BreakpointError::Setup(format!(
                    "patching syscall stubs in pid {pid} failed: {err}"
                )));
            }
        };

        let raw_tp = task
            .with_port(super::super::sys::SendRight::as_raw)
            .map_err(|e| BreakpointError::Setup(e.to_string()))?;
        let tid_map = access_table.tid_map();
        let traced = TracedProcess {
            task: Arc::clone(&task),
            saved_ports: Some(saved_ports),
            sites,
            patched_originals: originals,
            tid_map,
            expect_attach_sigstop: !held,
            ptraced: true,
            pending_exec_path: None,
            last_task_port_raw: raw_tp,
            exited: false,
        };
        traced.seed_leader_thread();

        // Pre-warm module mappings while the target is guaranteed alive so
        // async stack unwinding on the drain thread never races process exit.
        if let Some(ref stacks) = options.stacks {
            let mut guard = stacks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _ = guard.unwinding(crate::model::Pid::new(pid), None);
        }

        drop(suspend);

        let config = BreakerConfig {
            calls: options.calls.clone(),
            limits: options.limits,
            verbose: options.verbose,
            follow: options.follow,
            stacks: options.stacks.clone(),
            kept_per_second: options.kept_per_second,
        };
        let handler =
            SyscallBreakerHandler::new(pid, exc_send, traced, access_table.clone(), config, events);
        let session = MachExceptionSession::spawn_non_reaping(task, exc_port, None, handler)
            .map_err(|e| BreakpointError::Setup(e.to_string()))?;

        Ok((ActiveTarget { pid, session }, unmatched))
    }

    fn deliver_queued(
        mut queued: QueuedEvent,
        stacks: Option<&super::stacks::SharedStacks>,
        root_pid: Option<u32>,
        end: &mut Option<ProcessEnd>,
        sink: &mut impl Sink,
    ) {
        if let Some(raw) = queued.raw_stack.as_ref()
            && let Some(stacks) = stacks
            && let TraceEvent::Call(ref mut call) = queued.event
        {
            call.stack = Some(unwind_raw_stack(stacks, raw));
        }
        if let TraceEvent::Exit {
            process,
            end: proc_end,
            ..
        } = &queued.event
            && Some(process.get()) == root_pid
        {
            *end = Some(*proc_end);
        }
        sink.event(queued.event);
    }

    fn drain_loop(
        targets: Vec<ActiveTarget>,
        rx: &mpsc::Receiver<QueuedEvent>,
        stacks: Option<&super::stacks::SharedStacks>,
        stop: &AtomicBool,
        sink: &mut impl Sink,
    ) -> Finished {
        let root_pid = targets.first().map(|t| t.pid);
        let mut end: Option<ProcessEnd> = None;

        while !stop.load(Ordering::Relaxed) {
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(queued) => deliver_queued(queued, stacks, root_pid, &mut end, sink),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }

        for target in targets {
            target.session.stop_and_join();
        }

        while let Ok(queued) = rx.try_recv() {
            deliver_queued(queued, stacks, root_pid, &mut end, sink);
        }

        Finished { end }
    }

    /// Traces syscalls on a freshly launched process held at preload handoff
    /// (already marked `CS_DEBUGGED` via `PT_TRACE_ME`).
    pub fn trace_held(
        pid: u32,
        options: &TraceOptions,
        stop: &AtomicBool,
        sink: &mut impl Sink,
    ) -> Result<Finished, BreakpointError> {
        let table = ProcessAccessTable::new_session();
        trace_held_with(pid, options, &table, stop, sink)
    }

    /// Traces syscalls on a freshly launched process sharing `access_table`
    /// with the active profiler session.
    pub fn trace_held_with(
        pid: u32,
        options: &TraceOptions,
        access_table: &ProcessAccessTable,
        stop: &AtomicBool,
        sink: &mut impl Sink,
    ) -> Result<Finished, BreakpointError> {
        let (tx, rx) = mpsc::channel();
        let (active, unmatched) = start_one(pid, true, options, access_table, tx)?;
        if unmatched > 0 {
            sink.event(TraceEvent::Lost {
                time: sys::monotonic_ns(),
                count: unmatched,
                why: Loss::Unseen,
            });
        }
        sink.attached(pid);
        Ok(drain_loop(
            vec![active],
            &rx,
            options.stacks.as_ref(),
            stop,
            sink,
        ))
    }

    /// Attaches to an already-running macOS process via `PT_ATTACHEXC` and traces
    /// selected `svc #0x80` stubs inline.
    pub fn trace_running(
        pid: u32,
        options: &TraceOptions,
        stop: &AtomicBool,
        sink: &mut impl Sink,
    ) -> Result<Finished, BreakpointError> {
        let table = ProcessAccessTable::new_session();
        trace_running_with(pid, options, &table, stop, sink)
    }

    /// Attaches to an already-running macOS process sharing `access_table`.
    pub fn trace_running_with(
        pid: u32,
        options: &TraceOptions,
        access_table: &ProcessAccessTable,
        stop: &AtomicBool,
        sink: &mut impl Sink,
    ) -> Result<Finished, BreakpointError> {
        let (tx, rx) = mpsc::channel();
        let (active, unmatched) = start_one(pid, false, options, access_table, tx)?;
        if unmatched > 0 {
            sink.event(TraceEvent::Lost {
                time: sys::monotonic_ns(),
                count: unmatched,
                why: Loss::Unseen,
            });
        }
        sink.attached(pid);
        Ok(drain_loop(
            vec![active],
            &rx,
            options.stacks.as_ref(),
            stop,
            sink,
        ))
    }

    /// Attaches to multiple already-running macOS processes and merges their
    /// syscall streams into `sink`.
    pub fn trace_running_many(
        pids: &[u32],
        options: &TraceOptions,
        stop: &AtomicBool,
        sink: &mut impl Sink,
    ) -> Result<Finished, BreakpointError> {
        let table = ProcessAccessTable::new_session();
        trace_running_many_with(pids, options, &table, stop, sink)
    }

    /// Attaches to multiple already-running macOS processes sharing `access_table`.
    pub fn trace_running_many_with(
        pids: &[u32],
        options: &TraceOptions,
        access_table: &ProcessAccessTable,
        stop: &AtomicBool,
        sink: &mut impl Sink,
    ) -> Result<Finished, BreakpointError> {
        if pids.is_empty() {
            return Err(BreakpointError::Attach(
                "no process IDs provided for syscall tracing".to_owned(),
            ));
        }
        let (tx, rx) = mpsc::channel();
        let mut active = Vec::with_capacity(pids.len());
        let mut total_unmatched = 0_u64;
        for &pid in pids {
            match start_one(pid, false, options, access_table, tx.clone()) {
                Ok((target, unmatched)) => {
                    total_unmatched = total_unmatched.saturating_add(unmatched);
                    active.push(target);
                }
                Err(err) => {
                    for started in active {
                        started.session.stop_and_join();
                    }
                    return Err(err);
                }
            }
        }
        drop(tx);
        if total_unmatched > 0 {
            sink.event(TraceEvent::Lost {
                time: sys::monotonic_ns(),
                count: total_unmatched,
                why: Loss::Unseen,
            });
        }
        if let Some(&first) = pids.first() {
            sink.attached(first);
        }
        Ok(drain_loop(active, &rx, options.stacks.as_ref(), stop, sink))
    }
}

pub mod seccomp {
    use crate::syscalls::CallSet;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Instruction {
        pub code: u16,
        pub jt: u8,
        pub jf: u8,
        pub k: u32,
    }

    #[must_use]
    pub fn filter(_calls: &CallSet) -> Vec<Instruction> {
        Vec::new()
    }

    #[must_use]
    pub fn filter_with_fd(_calls: &CallSet, _fd: Option<u32>) -> Vec<Instruction> {
        Vec::new()
    }
}

pub mod bpf {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use super::{Finished, Sink, TraceOptions};

    pub const SMALLEST_RING: u32 = 256 << 10;

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct Shed(pub u8);

    impl Shed {
        pub const STACKS: Self = Self(1);
        pub const STRINGS: Self = Self(2);
        pub const SAMPLED: Self = Self(4);
        pub const STREAM: Self = Self(8);

        #[must_use]
        pub const fn has(self, other: Self) -> bool {
            self.0 & other.0 == other.0
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Exceptions {
        pub slow: Duration,
        pub per_second: u32,
        pub examples_per_minute: Option<u32>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct BpfOptions {
        pub count_only: bool,
        pub thread_stats: bool,
        pub stack_copy: bool,
        pub exceptions: Option<Exceptions>,
        pub streamed_per_second: Option<u32>,
        pub max_ring_bytes: Option<u32>,
        pub initial_go_layout: Option<super::super::bpf::sampler::RawGoLayout>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Missing {
        Kernel(String),
        Btf,
        Privileges(&'static str),
        UserNamespace,
        Lockdown,
    }

    impl std::fmt::Display for Missing {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Kernel(release) => write!(f, "Linux eBPF is unavailable on {release}"),
                Self::Btf => write!(f, "Linux BTF is unavailable on macOS"),
                Self::Privileges(missing) => write!(f, "this process {missing}"),
                Self::UserNamespace => write!(f, "Linux user namespaces are unavailable on macOS"),
                Self::Lockdown => write!(f, "the kernel is locked down"),
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Attachment {
        pub functions: Vec<String>,
        pub reason: String,
    }

    impl Attachment {
        #[must_use]
        pub const fn name(&self) -> &'static str {
            if self.functions.is_empty() {
                "tp_btf"
            } else {
                "fentry"
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Probe {
        pub release: String,
    }

    impl Probe {
        #[must_use]
        pub fn read() -> Self {
            Self {
                release: format!(
                    "macOS {}",
                    super::super::sys::os_product_version().unwrap_or_else(|| "unknown".to_owned())
                ),
            }
        }

        #[must_use]
        pub fn missing(&self) -> Option<Missing> {
            Some(Missing::Kernel(self.release.clone()))
        }

        pub fn check(&self) -> Result<(), BpfError> {
            Err(BpfError::Unavailable(
                "Linux eBPF syscall tracing is not available on macOS".to_owned(),
            ))
        }
    }

    #[must_use]
    pub fn setcap_command() -> String {
        String::new()
    }

    #[derive(Debug, thiserror::Error)]
    pub enum BpfError {
        #[error("{0}")]
        Unavailable(String),
        #[error("process {0} does not exist")]
        NoProcess(u32),
        #[error("loading the BPF programs failed: {0}")]
        Load(String),
        #[error("following what the program maps, for its stacks, failed: {0}")]
        Mappings(super::super::perf::OpenError),
    }

    #[derive(Debug)]
    pub struct Engine;

    impl Engine {
        pub fn load(_options: &TraceOptions, _engine: BpfOptions) -> Result<Self, BpfError> {
            Err(BpfError::Unavailable(
                "Linux eBPF syscall tracing is not available on macOS".to_owned(),
            ))
        }

        #[must_use]
        pub const fn session(&self) -> Option<u32> {
            None
        }

        #[must_use]
        pub const fn compatible(&self, _options: &TraceOptions, _engine: BpfOptions) -> bool {
            false
        }

        pub fn trace_running(
            &mut self,
            _pid: u32,
            _options: &TraceOptions,
            _engine: BpfOptions,
            _stop: &AtomicBool,
            _sink: &mut dyn Sink,
        ) -> Result<Finished, BpfError> {
            Err(BpfError::Unavailable(
                "Linux eBPF syscall tracing is not available on macOS".to_owned(),
            ))
        }

        pub fn trace_running_many(
            &mut self,
            _pids: &[u32],
            _options: &TraceOptions,
            _engine: BpfOptions,
            _stop: &AtomicBool,
            _sink: &mut dyn Sink,
        ) -> Result<Finished, BpfError> {
            Err(BpfError::Unavailable(
                "Linux eBPF syscall tracing is not available on macOS".to_owned(),
            ))
        }

        pub fn trace_held(
            &mut self,
            _pid: u32,
            _options: &TraceOptions,
            _engine: BpfOptions,
            _stop: &AtomicBool,
            _sink: &mut dyn Sink,
        ) -> Result<Finished, BpfError> {
            Err(BpfError::Unavailable(
                "Linux eBPF syscall tracing is not available on macOS".to_owned(),
            ))
        }
    }

    pub fn trace_running(
        _pid: u32,
        _options: &TraceOptions,
        _engine: BpfOptions,
        _stop: &AtomicBool,
        _sink: &mut dyn Sink,
    ) -> Result<Finished, BpfError> {
        Err(BpfError::Unavailable(
            "Linux eBPF syscall tracing is not available on macOS".to_owned(),
        ))
    }

    pub fn trace_running_many(
        _pids: &[u32],
        _options: &TraceOptions,
        _engine: BpfOptions,
        _stop: &AtomicBool,
        _sink: &mut dyn Sink,
    ) -> Result<Finished, BpfError> {
        Err(BpfError::Unavailable(
            "Linux eBPF syscall tracing is not available on macOS".to_owned(),
        ))
    }

    pub fn trace_held(
        _pid: u32,
        _options: &TraceOptions,
        _engine: BpfOptions,
        _stop: &AtomicBool,
        _sink: &mut dyn Sink,
    ) -> Result<Finished, BpfError> {
        Err(BpfError::Unavailable(
            "Linux eBPF syscall tracing is not available on macOS".to_owned(),
        ))
    }
}

pub mod ptrace {
    use std::process::Command;
    use std::sync::atomic::AtomicBool;

    use super::Sink;
    use crate::syscalls::captures::Limits;
    use crate::syscalls::{CallSet, ProcessEnd};

    #[derive(Debug, Clone)]
    pub struct TraceOptions {
        pub calls: CallSet,
        pub limits: Limits,
        pub verbose: bool,
        pub follow: bool,
        pub stacks: Option<super::stacks::SharedStacks>,
        pub kept_per_second: Option<u32>,
    }

    pub enum Target {
        Launch(Command),
        Attach(Vec<u32>),
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Finished {
        pub end: Option<ProcessEnd>,
    }

    #[derive(Debug, thiserror::Error)]
    pub enum TraceError {
        #[error("starting the program failed: {0}")]
        Spawn(#[source] std::io::Error),
        #[error("{0}")]
        Unsupported(&'static str),
    }

    #[must_use]
    pub fn monotonic() -> u64 {
        super::super::sys::monotonic_ns()
    }

    pub fn trace(
        _target: Target,
        _options: &TraceOptions,
        _stop: &AtomicBool,
        _sink: &mut impl Sink,
    ) -> Result<Finished, TraceError> {
        Err(TraceError::Unsupported(
            "ptrace syscall tracing is Linux-only",
        ))
    }

    pub fn trace_held(
        _pid: u32,
        _options: &TraceOptions,
        _stop: &AtomicBool,
        _sink: &mut impl Sink,
    ) -> Result<Finished, TraceError> {
        Err(TraceError::Unsupported(
            "ptrace syscall tracing is Linux-only",
        ))
    }
}

pub mod proc {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use super::{Sink, TraceOptions};

    pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(50);

    pub fn sample_running(
        _pids: &[u32],
        _interval: Duration,
        _trace: &TraceOptions,
        _stop: &AtomicBool,
        _sink: &mut impl Sink,
    ) -> Result<(), String> {
        Err("proc syscall sampling is Linux-only".to_owned())
    }
}
