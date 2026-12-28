//! Live Linux `ptrace` implementation of the 4 narrow target traits
//! (`TargetRead`, `ControlOps`, `ProcessDiscovery`, `RuntimeEnvOps`).

use std::cell::RefCell;
use std::fs;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::process::Command as ProcessCommand;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle, Thread, ThreadId as OsThreadId};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::libc;
use nix::sys::personality::{self, Persona};
use nix::sys::ptrace::{self, Options};
use nix::sys::signal::{self, Signal as NixSignal};
use nix::unistd::Pid;
use tokio::sync::mpsc;

use crate::arch::{FloatingRegisters, Registers};
use crate::backend::{ControllerMessage, FileIdentity};
use crate::control::{TargetError, backend_error};
use crate::debug_info::DebugInfo;
use crate::inspect::allocate_stop_id;
use crate::inspect::memory::MemoryAccessError;
use crate::protocol::{LaunchOptions, StopId};
use crate::target::errno::TargetErrno;
use crate::target::events::{PendingSignal, SignalMetadata, SyscallInfo, WaitEvent};
use crate::target::signals::Signal;
use crate::target::tls::{CLibrary, TlsModule};
use crate::target::traits::{
    AgentFiles, ControlOps, ModuleMapping, ProcessDiscovery, ProcessMappings, ProcessProgram,
    RuntimeEnvOps, TargetRead, Waiter, WaiterDriver,
};
use crate::{Error, ProcessId, Result, ThreadId, VirtualAddress};

use super::modules::{identify_mapped_module, load_bias, process_mappings_in, read_maps};
#[path = "signal_action.rs"]
mod signal_action;
use super::tls;
use super::{WAITER_THREAD_NAME, errno_from_nix, linux_pid, linux_tid, process_id, thread_id};

pub use crate::target::events::decode_siginfo;

fn sys_err(error: Errno) -> Error {
    backend_error(TargetError::System(errno_from_nix(error)))
}

fn seize_eperm_error(pid: Pid) -> Error {
    if let Ok(status) = super::proc_status::read_path(format!("/proc/{pid}/status"))
        && let Some(tracer_tid) = super::proc_status::tracer_pid(&status)
        && tracer_tid != 0
    {
        // Linux reports the tracer's thread ID in TracerPid; resolve to its
        // thread group leader (PID) so users see the actual process name/PID.
        let tracer_pid = super::proc_status::read_path(format!("/proc/{tracer_tid}/status"))
            .ok()
            .and_then(|tracer_status| super::proc_status::tgid(&tracer_status))
            .unwrap_or(tracer_tid);
        let tracer_name = fs::read_to_string(format!("/proc/{tracer_pid}/comm"))
            .ok()
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty());
        return backend_error(TargetError::AlreadyTraced {
            process: u64::try_from(pid.as_raw()).unwrap_or(0),
            tracer_pid,
            tracer_name,
        });
    }
    sys_err(Errno::EPERM)
}

pub fn process_program(pid: Pid) -> Result<ProcessProgram> {
    use std::os::unix::ffi::OsStrExt as _;

    let link = PathBuf::from(format!("/proc/{pid}/exe"));
    let path = fs::read_link(&link)?;
    let unreadable = |reason: String| {
        backend_error(TargetError::ProgramUnreadable {
            path: path.clone(),
            reason,
        })
    };

    if path.as_os_str().as_bytes().ends_with(b" (deleted)") {
        return Err(unreadable("it was deleted".to_owned()));
    }

    let (data, stamp) =
        crate::image::backing::read_input(&link).map_err(|error| unreadable(error.to_string()))?;

    Ok(ProcessProgram {
        c_library: CLibrary::of_executable(&data),
        identity: FileIdentity { inode: stamp.inode },
        path,
    })
}

/// Live `ptrace` handle pinned to the OS thread that created it (`!Send` plus runtime checks)
/// because Linux rejects `ptrace` calls from any thread other than the tracee's tracer.
pub struct LinuxPtrace {
    owner: OsThreadId,
    not_send: PhantomData<Rc<()>>,
    waiter: RefCell<Option<Thread>>,
    pub(super) hub: Option<super::tracer::HubMembership>,
}

impl LinuxPtrace {
    pub fn new() -> Self {
        Self {
            owner: thread::current().id(),
            not_send: PhantomData,
            waiter: RefCell::new(None),
            hub: None,
        }
    }

    pub(super) fn hosted(hub: super::tracer::HubMembership) -> Self {
        Self {
            hub: Some(hub),
            ..Self::new()
        }
    }

    pub fn route_here(&self, process: Pid) {
        self.assert_owner_thread();
        if let Some(hub) = &self.hub {
            hub.edge().start(process);
        }
    }

    fn assert_owner_thread(&self) {
        assert_eq!(
            self.owner,
            thread::current().id(),
            "ptrace called from non-controller thread"
        );
    }

    fn wake_waiter(&self) {
        if let Some(hub) = &self.hub {
            hub.edge().wake();
        }

        if let Some(waiter) = self.waiter.borrow().as_ref() {
            waiter.unpark();
        }
    }
}

impl TargetRead for LinuxPtrace {
    fn target_thread_id(
        &self,
        process: ProcessId,
        thread: ThreadId,
    ) -> Option<crate::runtime_model::TargetThreadId> {
        super::proc_status::target_thread_id(
            u32::try_from(process.get()).ok()?,
            u32::try_from(thread.get()).ok()?,
        )
    }

    fn target_thread_ids(
        &self,
        process: ProcessId,
        threads: &[ThreadId],
    ) -> Vec<(ThreadId, crate::runtime_model::TargetThreadId)> {
        let Ok(process) = u32::try_from(process.get()) else {
            return Vec::new();
        };
        let threads = threads
            .iter()
            .filter_map(|thread| u32::try_from(thread.get()).ok())
            .collect::<Vec<_>>();
        super::proc_status::target_thread_ids(process, &threads)
            .into_iter()
            .map(|(thread, target)| (ThreadId::new(u64::from(thread)), target))
            .collect()
    }

    fn read_word(&self, thread: ThreadId, address: u64) -> Result<u64> {
        self.assert_owner_thread();
        let pid = linux_tid(thread)?;
        let value = ptrace::read(pid, address as ptrace::AddressType).map_err(sys_err)?;
        Ok(u64::from_ne_bytes(value.to_ne_bytes()))
    }

    fn read_memory_word(
        &self,
        thread: ThreadId,
        address: u64,
    ) -> std::result::Result<u64, MemoryAccessError> {
        self.assert_owner_thread();
        let pid = linux_tid(thread).map_err(MemoryAccessError::Fatal)?;
        match ptrace::read(pid, address as ptrace::AddressType) {
            Ok(value) => Ok(u64::from_ne_bytes(value.to_ne_bytes())),
            Err(Errno::EFAULT | Errno::EIO) => Err(MemoryAccessError::Inaccessible),
            Err(error) => Err(MemoryAccessError::Fatal(sys_err(error))),
        }
    }

    fn read_block(&self, thread: ThreadId, address: u64, size: usize) -> Option<Vec<u8>> {
        use std::os::unix::fs::FileExt as _;
        self.assert_owner_thread();
        let pid = linux_tid(thread).ok()?;
        let file = std::fs::File::open(format!("/proc/{pid}/mem")).ok()?;
        let mut bytes = vec![0; size];
        file.read_exact_at(&mut bytes, address).ok()?;
        Some(bytes)
    }

    fn registers(&self, thread: ThreadId) -> Result<Registers> {
        self.assert_owner_thread();
        let pid = linux_tid(thread)?;
        ptrace::getregs(pid)
            .map(super::arch::registers_from_native)
            .map_err(sys_err)
    }

    fn auxv(&self, thread: ThreadId) -> Option<Vec<(u64, u64)>> {
        let pid = linux_tid(thread).ok()?;
        let bytes = fs::read(format!("/proc/{pid}/auxv")).ok()?;
        let (words, _) = bytes.as_chunks::<8>();
        Some(
            words
                .as_chunks::<2>()
                .0
                .iter()
                .map(|[key, value]| (u64::from_le_bytes(*key), u64::from_le_bytes(*value)))
                .take_while(|&(key, _)| key != 0)
                .collect(),
        )
    }

    fn floating_registers(&self, thread: ThreadId) -> Result<FloatingRegisters> {
        self.assert_owner_thread();
        let pid = linux_tid(thread)?;
        super::sys::floating_registers(pid).map_err(sys_err)
    }

    fn tls_address(
        &self,
        thread: ThreadId,
        module: TlsModule,
        offset: u64,
    ) -> std::result::Result<VirtualAddress, Arc<str>> {
        self.assert_owner_thread();
        let pid = linux_tid(thread).map_err(|e| Arc::<str>::from(e.to_string()))?;
        tls::tls_address(&tls::LiveProcess { pid }, pid, module, offset)
    }
}

impl ControlOps for LinuxPtrace {
    fn seize(&self, _process: ProcessId, thread: ThreadId, exit_kill: bool) -> Result<bool> {
        self.assert_owner_thread();
        let pid = linux_tid(thread)?;
        match ptrace::seize(pid, trace_options(exit_kill)) {
            Ok(()) => Ok(true),
            Err(Errno::ESRCH) => Ok(false),
            Err(Errno::EPERM) if thread_has_exited(pid) => Ok(false),
            Err(Errno::EPERM) => Err(seize_eperm_error(pid)),
            Err(error) => Err(sys_err(error)),
        }
    }

    fn interrupt(&self, thread: ThreadId) -> Result<bool> {
        self.assert_owner_thread();
        let pid = linux_tid(thread)?;
        let interrupted = interrupt_outcome(pid, ptrace::interrupt(pid))?;
        if interrupted {
            self.wake_waiter();
        }

        Ok(interrupted)
    }

    fn detach(&self, thread: ThreadId, signal: Option<Signal>) -> Result<bool> {
        self.assert_owner_thread();
        let pid = linux_tid(thread)?;
        match ptrace_with_signal(ptrace::Request::PTRACE_DETACH, pid, signal) {
            Ok(()) => Ok(true),
            Err(Errno::ESRCH) => Ok(false),
            Err(error) => Err(sys_err(error)),
        }
    }

    fn kill(&self, process: ProcessId, signal: Signal) -> Result<()> {
        self.assert_owner_thread();
        let pid = linux_pid(process)?;
        let signal = NixSignal::try_from(signal.number()).map_err(sys_err)?;
        let result = signal::kill(pid, signal);
        self.wake_waiter();

        match result {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(error) => Err(sys_err(error)),
        }
    }

    fn reap(&self, process: ProcessId) -> Result<()> {
        self.assert_owner_thread();
        let pid = linux_pid(process)?;
        wait_for(pid, libc::__WALL).map(|_| ()).map_err(sys_err)
    }

    fn poll_status(&self, thread: ThreadId) -> Option<WaitEvent> {
        self.assert_owner_thread();
        let pid = linux_tid(thread).ok()?;
        wait_for(pid, libc::__WALL | libc::WNOHANG).ok().flatten()
    }

    fn wait_status(&self, thread: ThreadId) -> std::result::Result<WaitEvent, TargetErrno> {
        self.assert_owner_thread();
        let pid = linux_tid(thread).map_err(|_| TargetErrno::EINVAL)?;
        loop {
            match wait_for(pid, libc::__WALL) {
                Ok(Some(status)) => return Ok(status),
                Ok(None) | Err(Errno::EINTR) => {}
                Err(error) => return Err(errno_from_nix(error)),
            }
        }
    }

    fn write_word(&self, thread: ThreadId, address: u64, value: u64) -> Result<()> {
        self.assert_owner_thread();
        let pid = linux_tid(thread)?;
        let value = libc::c_long::from_ne_bytes(value.to_ne_bytes());
        ptrace::write(pid, address as ptrace::AddressType, value).map_err(sys_err)
    }

    fn continue_execution(&self, thread: ThreadId, signal: Option<Signal>) -> Result<()> {
        self.assert_owner_thread();
        let pid = linux_tid(thread)?;
        ptrace_with_signal(ptrace::Request::PTRACE_CONT, pid, signal).map_err(sys_err)?;
        self.wake_waiter();
        Ok(())
    }

    fn continue_during_shutdown(&self, thread: ThreadId) -> Result<()> {
        self.assert_owner_thread();
        let pid = linux_tid(thread)?;
        let result = ptrace_with_signal(ptrace::Request::PTRACE_CONT, pid, Some(Signal::SIGKILL));
        self.wake_waiter();

        match result {
            Ok(()) | Err(Errno::ESRCH) => Ok(()),
            Err(error) => Err(sys_err(error)),
        }
    }

    fn step(&self, thread: ThreadId, signal: Option<Signal>) -> Result<()> {
        self.assert_owner_thread();
        let pid = linux_tid(thread)?;
        ptrace_with_signal(ptrace::Request::PTRACE_SINGLESTEP, pid, signal).map_err(sys_err)?;
        self.wake_waiter();
        Ok(())
    }

    fn continue_to_syscall(&self, thread: ThreadId, signal: Option<Signal>) -> Result<()> {
        self.assert_owner_thread();
        let pid = linux_tid(thread)?;
        ptrace_with_signal(ptrace::Request::PTRACE_SYSCALL, pid, signal).map_err(sys_err)?;
        self.wake_waiter();
        Ok(())
    }

    fn syscall_info(&self, thread: ThreadId) -> std::result::Result<SyscallInfo, TargetErrno> {
        self.assert_owner_thread();
        let pid = linux_tid(thread).map_err(|_| TargetErrno::EINVAL)?;
        super::syscalls::info::syscall_info(pid).map_err(errno_from_nix)
    }

    fn set_registers(&self, thread: ThreadId, registers: Registers) -> Result<()> {
        self.assert_owner_thread();
        let pid = linux_tid(thread)?;
        let native = super::arch::registers_to_native(&registers)
            .ok_or_else(|| backend_error(TargetError::UnsupportedRegisterWrite))?;
        ptrace::setregs(pid, native).map_err(sys_err)
    }

    fn set_options(&self, thread: ThreadId, exit_kill: bool) -> Result<()> {
        self.assert_owner_thread();
        let pid = linux_tid(thread)?;
        ptrace::setoptions(pid, trace_options(exit_kill)).map_err(sys_err)
    }

    fn event_message(&self, thread: ThreadId) -> Result<i64> {
        self.assert_owner_thread();
        let pid = linux_tid(thread)?;
        ptrace::getevent(pid).map_err(sys_err)
    }

    fn signal_metadata(
        &self,
        thread: ThreadId,
    ) -> std::result::Result<SignalMetadata, TargetErrno> {
        self.assert_owner_thread();
        let pid = linux_tid(thread).map_err(|_| TargetErrno::EINVAL)?;
        super::sys::siginfo(pid)
            .map(|bytes| decode_siginfo(&bytes).1)
            .map_err(errno_from_nix)
    }

    fn request_stop(&self, process: ProcessId, thread: ThreadId) -> Result<()> {
        self.assert_owner_thread();
        let process = linux_pid(process)?;
        let thread = linux_tid(thread)?;
        tgkill(process, thread, Signal::SIGSTOP)?;
        self.wake_waiter();
        Ok(())
    }

    fn queued_signal(&self, thread: ThreadId, signal: Signal) -> Result<bool> {
        self.assert_owner_thread();
        let pid = linux_tid(thread)?;
        let status = match super::proc_status::read_path(format!("/proc/{pid}/status")) {
            Ok(status) => status,
            Err(error) if super::proc_status::gone(&error) => return Ok(false),
            Err(error) => return Err(error.into()),
        };

        queued_in_status(&status, signal).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("/proc/{pid}/status has missing or malformed signal masks"),
            )
            .into()
        })
    }

    fn signal_ignored(&self, _process: ProcessId, thread: ThreadId, signal: Signal) -> bool {
        self.assert_owner_thread();
        let Ok(pid) = linux_tid(thread) else {
            return false;
        };
        let Ok(status) = super::proc_status::read_path(format!("/proc/{pid}/status")) else {
            return false;
        };
        ignored_in_status(&status, signal).unwrap_or(false)
    }

    fn executable(&self, thread: ThreadId, address: VirtualAddress) -> Result<bool> {
        self.assert_owner_thread();
        let pid = linux_tid(thread)?;
        let maps = read_maps(pid)?;
        Ok(maps_executable(&maps, address))
    }

    fn read_debug_register(
        &self,
        thread: ThreadId,
        index: usize,
    ) -> std::result::Result<u64, TargetErrno> {
        self.assert_owner_thread();
        let pid = linux_tid(thread).map_err(|_| TargetErrno::EINVAL)?;
        ptrace::read_user(pid, debug_register_offset(index))
            .map(|value| u64::from_ne_bytes(value.to_ne_bytes()))
            .map_err(errno_from_nix)
    }

    fn write_debug_register(
        &self,
        thread: ThreadId,
        index: usize,
        value: u64,
    ) -> std::result::Result<(), TargetErrno> {
        self.assert_owner_thread();
        let pid = linux_tid(thread).map_err(|_| TargetErrno::EINVAL)?;
        ptrace::write_user(
            pid,
            debug_register_offset(index),
            libc::c_long::from_ne_bytes(value.to_ne_bytes()),
        )
        .map_err(errno_from_nix)
    }
}

impl ProcessDiscovery for LinuxPtrace {
    fn spawn_waiter(
        &self,
        process: ProcessId,
        messages: mpsc::Sender<ControllerMessage>,
    ) -> Result<Waiter> {
        self.assert_owner_thread();
        let process = linux_pid(process)?;
        if let Some(hub) = &self.hub {
            hub.edge().start(process);
            return Ok(Waiter::new(Box::new(hub.edge().clone())));
        }

        let waiter = spawn_waiter_thread(messages)?;
        *self.waiter.borrow_mut() = Some(waiter.handle.thread().clone());
        Ok(Waiter::new(Box::new(waiter)))
    }

    fn process_threads(&self, process: ProcessId) -> Result<Vec<ThreadId>> {
        self.assert_owner_thread();
        let process = linux_pid(process)?;
        Ok(process_threads(process)?
            .into_iter()
            .map(thread_id)
            .collect())
    }

    fn traced_children(&self, process: ProcessId, thread: ThreadId) -> Vec<ThreadId> {
        self.assert_owner_thread();
        let (Ok(process), Ok(thread)) = (linux_pid(process), linux_tid(thread)) else {
            return Vec::new();
        };

        let tracer = nix::unistd::gettid();
        let Ok(children) = fs::read_to_string(format!("/proc/{process}/task/{thread}/children"))
        else {
            return Vec::new();
        };

        children
            .split_whitespace()
            .filter_map(|child| child.parse().ok().map(Pid::from_raw))
            .filter(|&child| tracer_of(child) == Some(tracer))
            .map(thread_id)
            .collect()
    }

    fn thread_name(&self, process: ProcessId, thread: ThreadId) -> Option<Arc<str>> {
        let process = linux_pid(process).ok()?;
        let thread = linux_tid(thread).ok()?;
        let name = fs::read_to_string(format!("/proc/{process}/task/{thread}/comm")).ok()?;
        let name = name.strip_suffix('\n').unwrap_or(&name);
        (!name.is_empty()).then(|| Arc::from(name))
    }

    fn thread_group_id(&self, thread: ThreadId) -> Result<ProcessId> {
        self.assert_owner_thread();
        let pid = linux_tid(thread)?;
        Ok(process_id(thread_group_id(pid)?))
    }

    fn process_start_time(&self, process: ProcessId) -> Option<u64> {
        let raw = i32::try_from(process.get()).ok()?;
        crate::backend::process_start_time(raw)
    }

    fn tracer_process(&self) -> i32 {
        i32::try_from(std::process::id()).unwrap_or(i32::MAX)
    }

    fn allocate_stop_id(&self) -> Result<StopId> {
        allocate_stop_id()
    }

    fn identify_module(&self, mapping: &ModuleMapping) -> Option<(PathBuf, crate::LoadBias)> {
        identify_mapped_module(mapping)
    }

    fn load_modules(
        &self,
        modules: &[(PathBuf, crate::ModuleImageId)],
        search: &crate::debug_info::DebugFileSearch,
    ) -> Vec<Result<DebugInfo>> {
        crate::debug_info::load_modules(modules, search)
    }

    fn load_bias(
        &self,
        process: ProcessId,
        executable: &Path,
        image_base: u64,
        identity: FileIdentity,
    ) -> Result<crate::LoadBias> {
        self.assert_owner_thread();
        let pid = linux_pid(process)?;
        load_bias(pid, executable, image_base, identity)
    }

    fn process_program(&self, process: ProcessId) -> Result<ProcessProgram> {
        self.assert_owner_thread();
        let pid = linux_pid(process)?;
        process_program(pid)
    }

    fn module_mappings(&self, thread: ThreadId) -> Result<ProcessMappings> {
        self.assert_owner_thread();
        let pid = linux_tid(thread)?;
        let mut mappings = process_mappings_in(&read_maps(pid)?)?;
        in_process_root(pid, &mut mappings.files);
        in_process_root(pid, &mut mappings.headers);

        Ok(mappings)
    }

    fn spawn(&self, executable: &Path, options: LaunchOptions) -> Result<ProcessId> {
        self.assert_owner_thread();
        let mut command = ProcessCommand::new(executable);
        command.args(options.arguments);
        for (name, value) in options.environment {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }

        if let Some(directory) = options.working_directory {
            command.current_dir(directory);
        }

        if let Some(stdin) = options.stdin {
            command.stdin(stdin);
        }

        if let Some(stdout) = options.stdout {
            command.stdout(stdout);
        }

        if let Some(stderr) = options.stderr {
            command.stderr(stderr);
        }

        trace_child(&mut command);
        let child = command.spawn()?;

        Ok(ProcessId::new(u64::from(child.id())))
    }
    #[cfg(debug_assertions)]
    fn inject_waiter_panic(&self) {
        super::wait_hub::inject_panic();
    }
}

impl RuntimeEnvOps for LinuxPtrace {
    fn agent_files(
        &self,
        process: ProcessId,
        library: &[u8],
    ) -> std::result::Result<Box<dyn AgentFiles>, Arc<str>> {
        self.assert_owner_thread();
        let pid = linux_pid(process).map_err(|e| Arc::<str>::from(e.to_string()))?;
        super::agent_files::create(pid, library)
    }

    fn python_launch(
        &self,
        executable: &Path,
        environment: &mut Vec<(std::ffi::OsString, Option<std::ffi::OsString>)>,
        follows: bool,
    ) -> std::result::Result<Option<crate::control::python_launch::PythonLaunch>, Arc<str>> {
        crate::control::python_launch::PythonLaunch::prepare(executable, environment, follows)
    }

    fn node_launch(
        &self,
        executable: &Path,
        environment: &mut Vec<(std::ffi::OsString, Option<std::ffi::OsString>)>,
        follows: bool,
        tracer: u32,
    ) -> std::result::Result<Option<crate::control::node_launch::NodeLaunch>, Arc<str>> {
        crate::control::node_launch::NodeLaunch::prepare(executable, environment, follows, tracer)
    }

    fn loopback_listeners(
        &self,
        process: ProcessId,
    ) -> std::result::Result<Vec<std::net::SocketAddr>, Arc<str>> {
        crate::backend::loopback_listeners(process)
    }

    fn loopback_port_occupied_by_other(&self, process: ProcessId, port: u16) -> bool {
        super::loopback_port_occupied_by_other(process, port)
    }

    fn open_inspector_signal(
        &self,
        thread: ThreadId,
        native_handler: u64,
        interrupted: &mut Option<PendingSignal>,
    ) -> std::result::Result<bool, Arc<str>> {
        self.assert_owner_thread();
        let pid = linux_tid(thread).map_err(|e| Arc::<str>::from(e.to_string()))?;
        signal_action::open_inspector(self, pid, native_handler, interrupted)
            .map_err(|error| error.to_string().into())
    }

    fn python_join(
        &self,
        executable: &Path,
        process: ProcessId,
    ) -> std::result::Result<Option<crate::control::python_launch::PythonLaunch>, Arc<str>> {
        crate::control::python_launch::PythonLaunch::join(executable, process)
    }
}

pub fn maps_executable(maps: &str, address: VirtualAddress) -> bool {
    maps.lines().any(|line| {
        let mut fields = line.split_whitespace();
        let (Some(range), Some(permissions)) = (fields.next(), fields.next()) else {
            return false;
        };

        let Some((start, end)) = range.split_once('-') else {
            return false;
        };

        let (Ok(start), Ok(end)) = (u64::from_str_radix(start, 16), u64::from_str_radix(end, 16))
        else {
            return false;
        };

        (start..end).contains(&address.get()) && permissions.as_bytes().get(2) == Some(&b'x')
    })
}

pub fn queued_in_status(status: &[u8], signal: Signal) -> Option<bool> {
    let pending = super::proc_status::hex_field(status, b"SigPnd:")?;
    let blocked = super::proc_status::hex_field(status, b"SigBlk:")?;
    let bit = 1 << (signal.number() - 1);
    Some(pending & bit != 0 && blocked & bit == 0)
}

pub fn ignored_in_status(status: &[u8], signal: Signal) -> Option<bool> {
    let shift = u32::try_from(signal.number().checked_sub(1)?).ok()?;
    let bit = 1_u64.checked_shl(shift)?;
    let ignored = super::proc_status::hex_field(status, b"SigIgn:")?;
    Some(ignored & bit != 0)
}

fn debug_register_offset(index: usize) -> ptrace::AddressType {
    assert!(index < 8, "x86-64 has eight debug registers");
    (std::mem::offset_of!(libc::user, u_debugreg) + index * std::mem::size_of::<u64>())
        as ptrace::AddressType
}

const WAITER_MIN_POLL: Duration = Duration::from_micros(20);
const WAITER_MAX_POLL: Duration = Duration::from_millis(5);

struct WaiterThread {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

impl WaiterDriver for WaiterThread {
    fn failed(&self) -> bool {
        false
    }

    fn stop_and_join(self: Box<Self>, serve: &mut dyn FnMut()) -> Result<()> {
        self.stop.store(true, Ordering::Release);
        self.handle.thread().unpark();
        while !self.handle.is_finished() {
            serve();
            thread::sleep(Duration::from_millis(1));
        }

        self.handle.join().map_err(|_| Error::BackendThreadPanicked)
    }
}

fn spawn_waiter_thread(messages: mpsc::Sender<ControllerMessage>) -> Result<WaiterThread> {
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let handle = thread::Builder::new()
        .name(WAITER_THREAD_NAME.into())
        .spawn(move || {
            let mut interval = WAITER_MIN_POLL;

            while !thread_stop.load(Ordering::Acquire) {
                let status = match wait_for(Pid::from_raw(-1), libc::__WALL | libc::WNOHANG) {
                    Ok(Some(status)) => status,
                    Ok(None) => {
                        let parked = Instant::now();
                        thread::park_timeout(interval);

                        interval = if parked.elapsed() < interval {
                            WAITER_MIN_POLL
                        } else {
                            interval.saturating_mul(2).min(WAITER_MAX_POLL)
                        };

                        continue;
                    }
                    Err(Errno::EINTR) => continue,
                    Err(_) => break,
                };

                interval = WAITER_MIN_POLL;
                if messages
                    .blocking_send(ControllerMessage::Wait(status))
                    .is_err()
                {
                    break;
                }
            }

            record!("exited");
        })?;

    Ok(WaiterThread { stop, handle })
}

fn trace_child(command: &mut ProcessCommand) {
    super::sys::before_exec(
        command,
        super::sys::BeforeExec {
            dies_with_parent: true,
            fixed_addresses: true,
            traced: true,
            ..Default::default()
        },
    );
}

pub fn disable_address_randomization() {
    if let Ok(persona) = personality::get() {
        let _ = personality::set(persona | Persona::ADDR_NO_RANDOMIZE);
    }
}

fn tgkill(process: Pid, thread: Pid, signal: Signal) -> Result<()> {
    super::sys::tgkill(process, thread, signal.number()).map_err(sys_err)
}

pub fn pidfd_open(process: Pid) -> std::result::Result<std::os::fd::OwnedFd, Errno> {
    let process = rustix::process::Pid::from_raw(process.as_raw()).ok_or(Errno::EINVAL)?;
    rustix::process::pidfd_open(process, rustix::process::PidfdFlags::empty()).map_err(errno)
}

pub fn pidfd_send_signal(
    handle: &std::os::fd::OwnedFd,
    signal: Signal,
) -> std::result::Result<(), Errno> {
    let signal = rustix::process::Signal::from_named_raw(signal.number()).ok_or(Errno::EINVAL)?;
    rustix::process::pidfd_send_signal(handle, signal).map_err(errno)
}

pub const fn errno(error: rustix::io::Errno) -> Errno {
    Errno::from_raw(error.raw_os_error())
}

pub fn wait_for(pid: Pid, options: libc::c_int) -> std::result::Result<Option<WaitEvent>, Errno> {
    let options = rustix::process::WaitOptions::from_bits_retain(options.cast_unsigned());

    let waited = match pid.as_raw() {
        -1 => rustix::process::wait(options),
        raw => rustix::process::Pid::from_raw(raw).map_or(Err(rustix::io::Errno::INVAL), |child| {
            rustix::process::waitpid(Some(child), options)
        }),
    };

    let event = match waited {
        Ok(None) => return Ok(None),
        Ok(Some((child, status))) => {
            let pid = child.as_raw_nonzero().get();

            if status.exited() || status.signaled() {
                super::reaped::REAPED.leave(pid.cast_unsigned(), status.as_raw());
            }

            super::signals::decode_wait_status(Pid::from_raw(pid), status.as_raw())
        }
        Err(error) => Err(errno(error)),
    };

    #[cfg(debug_assertions)]
    match &event {
        Ok(event) => record!("{event}"),
        Err(error) => record!("waitpid {pid} -> error {error}"),
    }

    event.map(Some)
}

pub fn ptrace_with_signal(
    request: ptrace::Request,
    pid: Pid,
    signal: Option<Signal>,
) -> std::result::Result<(), Errno> {
    super::sys::ptrace_with_signal(request, pid, signal.map(Signal::number))
}

pub fn thread_group_id(pid: Pid) -> Result<Pid> {
    let path = format!("/proc/{pid}/status");
    let status = super::proc_status::read_path(&path)?;
    super::proc_status::tgid(&status)
        .and_then(|group| i32::try_from(group).ok())
        .map(Pid::from_raw)
        .ok_or_else(|| backend_error(TargetError::ProcFile(path)))
}

pub fn process_threads(process: Pid) -> Result<Vec<Pid>> {
    let mut threads = fs::read_dir(format!("/proc/{process}/task"))?
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let raw = entry.file_name().to_str()?.parse::<i32>().ok()?;
            (raw > 0).then_some(Pid::from_raw(raw))
        })
        .collect::<Vec<_>>();
    threads.sort_unstable();
    Ok(threads)
}

pub fn interrupt_outcome(pid: Pid, result: nix::Result<()>) -> Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(Errno::ESRCH) => Ok(false),
        Err(Errno::EIO) if thread_has_exited(pid) => Ok(false),
        Err(error) => Err(sys_err(error)),
    }
}

fn tracer_of(pid: Pid) -> Option<Pid> {
    let status = super::proc_status::read_path(format!("/proc/{pid}/status")).ok()?;
    super::proc_status::tracer_pid(&status)
        .filter(|tracer| *tracer != 0)
        .and_then(|tracer| i32::try_from(tracer).ok())
        .map(Pid::from_raw)
}

fn thread_has_exited(pid: Pid) -> bool {
    match super::proc_status::read_path(format!("/proc/{pid}/stat")) {
        Ok(stat) => matches!(super::proc_status::stat_state(&stat), Some(b'Z' | b'X')),
        Err(error) => super::proc_status::gone(&error),
    }
}

pub fn trace_options(exit_kill: bool) -> Options {
    let common = Options::PTRACE_O_TRACECLONE
        | Options::PTRACE_O_TRACEFORK
        | Options::PTRACE_O_TRACEVFORK
        | Options::PTRACE_O_TRACEVFORKDONE
        | Options::PTRACE_O_TRACEEXEC
        | Options::PTRACE_O_TRACEEXIT
        | Options::PTRACE_O_TRACESYSGOOD;

    if exit_kill {
        common | Options::PTRACE_O_EXITKILL
    } else {
        common
    }
}

/// Rewrites mapped file paths through `/proc/<pid>/root` when the tracee runs in a
/// different mount namespace or chroot, matching by inode to confirm the same file.
fn in_process_root(pid: Pid, files: &mut [ModuleMapping]) {
    use std::os::unix::fs::MetadataExt as _;
    for mapping in files {
        let same = |path: &Path| fs::metadata(path).is_ok_and(|meta| meta.ino() == mapping.inode);

        if mapping.deleted || same(&mapping.path) {
            continue;
        }

        let Ok(relative) = mapping.path.strip_prefix("/") else {
            continue;
        };

        let rooted = Path::new("/proc")
            .join(pid.as_raw().to_string())
            .join("root")
            .join(relative);

        if same(&rooted) {
            mapping.path = rooted;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queued_signals_are_read_from_the_threads_unblocked_pending_set() {
        let status = |pending: &str, blocked: &str| {
            format!(
                "Name:\tworker\nShdPnd:\t0000000000020010\nSigPnd:\t{pending}\nSigBlk:\t{blocked}\n"
            )
            .into_bytes()
        };

        let trap = |status: &[u8]| queued_in_status(status, Signal::SIGTRAP).expect("valid masks");
        assert!(trap(&status("0000000000000010", "0000000000000000")));
        assert!(trap(&status("0000000000010110", "0000000000000100")));
        assert!(
            !trap(&status("0000000000000010", "0000000000000010")),
            "a blocked trap cannot be dequeued by resuming"
        );
        assert!(
            !trap(&status("0000000000000000", "0000000000000000")),
            "a process-wide trap is not the thread's own"
        );
        assert_eq!(
            queued_in_status(b"SigPnd:\tnot-hex\n", Signal::SIGTRAP),
            None
        );
        assert_eq!(queued_in_status(b"", Signal::SIGTRAP), None);
    }

    #[test]
    fn pending_signals_with_unreadable_blocking_masks_are_not_classified() {
        let status = b"SigPnd: 0000000000000010\nSigBlk: invalid\n";
        assert_eq!(
            queued_in_status(status, Signal::SIGTRAP),
            None,
            "a malformed blocking mask cannot prove the trap is unblocked"
        );
    }

    #[test]
    fn an_interrupt_refused_with_eio_means_gone_only_for_a_thread_that_exited() {
        let mut exited = std::process::Command::new("true")
            .spawn()
            .expect("spawn a process");
        let pid = Pid::from_raw(i32::try_from(exited.id()).expect("pid fits i32"));
        let stat = format!("/proc/{pid}/stat");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);

        while !std::fs::read_to_string(&stat).is_ok_and(|stat| {
            stat.rsplit_once(')')
                .and_then(|(_, fields)| fields.split_whitespace().next())
                == Some("Z")
        }) {
            assert!(std::time::Instant::now() < deadline, "{pid} did not exit");
            std::thread::yield_now();
        }

        let gone = interrupt_outcome(pid, Err(Errno::EIO));
        exited.wait().expect("reap the process");
        assert!(!gone.expect("an exited thread is gone"));

        assert!(interrupt_outcome(nix::unistd::gettid(), Err(Errno::EIO)).is_err());
    }
}
