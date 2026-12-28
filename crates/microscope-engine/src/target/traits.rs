//! Four narrow OS-neutral target traits (`TargetRead`, `ControlOps`,
//! `ProcessDiscovery`, `RuntimeEnvOps`) plus their blanket composite
//! `LiveTraceOps`, opaque `Waiter`, and shared mapping/error types.

use std::collections::BTreeMap;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::sync::mpsc;

use crate::arch::{FloatingRegisters, Registers};
use crate::backend::{ControllerMessage, FileIdentity};
use crate::control::memory::{install_site, lift_site, reinstall_site, remove_site};
use crate::control::trap::Lift;
use crate::control::{BreakpointOwner, BreakpointSite, TargetError, backend_error};
use crate::debug_info::DebugInfo;
use crate::inspect::memory::MemoryAccessError;
use crate::protocol::{LaunchOptions, StopId};
use crate::target::errno::TargetErrno;
use crate::target::events::{PendingSignal, SignalMetadata, SyscallInfo, WaitEvent};
use crate::target::signals::Signal;
use crate::target::tls::{CLibrary, TlsModule};
use crate::{ProcessId, Result, TargetDescription, ThreadId, VirtualAddress};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ModuleMapping {
    pub path: PathBuf,
    pub inode: u64,
    pub start: u64,
    pub file_offset: u64,
    pub deleted: bool,
    pub executable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnonymousCode {
    pub range: Range<u64>,
    pub writable: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessMappings {
    pub files: Vec<ModuleMapping>,
    pub headers: Vec<ModuleMapping>,
    pub vdso: Option<Range<u64>>,
    pub anonymous_code: Vec<AnonymousCode>,
    pub file_code: BTreeMap<u64, Vec<Range<u64>>>,
}

pub struct ProcessProgram {
    pub path: PathBuf,
    pub identity: FileIdentity,
    pub c_library: CLibrary,
}

pub trait AgentFiles: std::fmt::Debug + Send {
    fn library(&self) -> std::result::Result<&str, Arc<str>>;
    fn script(&mut self, generation: u64, source: &str) -> std::result::Result<String, Arc<str>>;
    fn anchor(&mut self, thread: ThreadId) -> std::result::Result<(), Arc<str>>;
    fn acknowledge(&mut self, generation: u64) -> std::result::Result<(), Arc<str>>;
    fn wake_byte(&self, _byte: u8) {}
    fn wake(&self) {
        self.wake_byte(b'\n');
    }
    fn wake_pause(&self) -> bool {
        false
    }
    fn cancel_pause(&self) {
        self.wake_byte(b'c');
    }
    fn init_error(&self) -> Option<Arc<str>> {
        None
    }
    fn close(&mut self) -> std::result::Result<(), Arc<str>>;
    fn close_after_target_exit(&mut self) -> std::result::Result<(), Arc<str>>;
}

pub trait WaiterDriver: Send {
    fn failed(&self) -> bool;
    fn stop_and_join(self: Box<Self>, serve: &mut dyn FnMut()) -> Result<()>;
}

pub struct Waiter {
    driver: Option<Box<dyn WaiterDriver>>,
}

impl Waiter {
    #[must_use]
    pub const fn external() -> Self {
        Self { driver: None }
    }

    #[must_use]
    pub fn new(driver: Box<dyn WaiterDriver>) -> Self {
        Self {
            driver: Some(driver),
        }
    }

    #[must_use]
    pub fn failed(&self) -> bool {
        self.driver.as_deref().is_some_and(WaiterDriver::failed)
    }

    pub fn stop_and_join(self, mut serve: impl FnMut()) -> Result<()> {
        self.driver
            .map_or(Ok(()), |driver| driver.stop_and_join(&mut serve))
    }
}

/// Read-only inspection operations implemented by live backends, post-mortem
/// core dumps, and `FakeTrace`.
pub trait TargetRead {
    fn target(&self) -> TargetDescription {
        TargetDescription::X86_64
    }

    fn target_thread_id(
        &self,
        _process: ProcessId,
        _thread: ThreadId,
    ) -> Option<crate::runtime_model::TargetThreadId> {
        None
    }

    fn target_thread_ids(
        &self,
        process: ProcessId,
        threads: &[ThreadId],
    ) -> Vec<(ThreadId, crate::runtime_model::TargetThreadId)> {
        threads
            .iter()
            .filter_map(|&thread| Some((thread, self.target_thread_id(process, thread)?)))
            .collect()
    }

    /// Returns the target-namespace process ID (`os.getpid()` inside the target).
    ///
    /// On Linux this reads the main thread's PID-namespace TID via
    /// `target_thread_ids` (since thread-group leader TID == PID). On macOS,
    /// where `main_thread` is a 64-bit Mach thread ID distinct from the BSD PID
    /// and there are no PID namespaces, the macOS backend overrides this to
    /// return `process.get()` directly.
    fn target_process_id(
        &self,
        process: ProcessId,
        main_thread: ThreadId,
    ) -> std::result::Result<crate::runtime_model::TargetProcessId, &'static str> {
        let mut identities = self
            .target_thread_ids(process, &[main_thread])
            .into_iter()
            .filter(|(host, _)| *host == main_thread);
        let (_, target) = identities
            .next()
            .ok_or("the target process's PID namespace identity is unproven")?;
        if identities.next().is_some() {
            return Err("the target process's PID namespace identity is ambiguous");
        }
        crate::runtime_model::TargetProcessId::new(target.get())
            .ok_or("the target process id is invalid")
    }

    fn read_word(&self, thread: ThreadId, address: u64) -> Result<u64>;

    fn read_memory_word(
        &self,
        thread: ThreadId,
        address: u64,
    ) -> std::result::Result<u64, MemoryAccessError> {
        self.read_word(thread, address)
            .map_err(MemoryAccessError::Fatal)
    }

    fn read_block(&self, _thread: ThreadId, _address: u64, _size: usize) -> Option<Vec<u8>> {
        None
    }

    fn registers(&self, thread: ThreadId) -> Result<Registers>;

    fn auxv(&self, _thread: ThreadId) -> Option<Vec<(u64, u64)>> {
        None
    }

    fn memory_written(&self, _address: u64) -> bool {
        true
    }

    fn floating_registers(&self, _thread: ThreadId) -> Result<FloatingRegisters> {
        Err(backend_error(TargetError::UnsupportedFloatingRegisters))
    }

    fn optional_floating_registers(&self, thread: ThreadId) -> Option<FloatingRegisters> {
        self.floating_registers(thread).ok()
    }

    fn tls_address(
        &self,
        _thread: ThreadId,
        _module: TlsModule,
        _offset: u64,
    ) -> std::result::Result<VirtualAddress, Arc<str>> {
        Err("thread-local storage lookup is unsupported by this target".into())
    }
}

/// Low-level target control, register/memory writes, debug registers, and software breakpoints.
pub trait ControlOps: TargetRead {
    fn seize(&self, process: ProcessId, thread: ThreadId, exit_kill: bool) -> Result<bool>;

    fn interrupt(&self, thread: ThreadId) -> Result<bool>;

    fn detach(&self, thread: ThreadId, signal: Option<Signal>) -> Result<bool>;

    fn kill(&self, process: ProcessId, signal: Signal) -> Result<()>;

    fn reap(&self, process: ProcessId) -> Result<()>;

    fn wait_status(&self, thread: ThreadId) -> std::result::Result<WaitEvent, TargetErrno>;

    fn poll_status(&self, _thread: ThreadId) -> Option<WaitEvent> {
        None
    }

    fn write_word(&self, thread: ThreadId, address: u64, value: u64) -> Result<()>;

    fn continue_execution(&self, thread: ThreadId, signal: Option<Signal>) -> Result<()>;

    fn continue_during_shutdown(&self, thread: ThreadId) -> Result<()>;

    fn step(&self, thread: ThreadId, signal: Option<Signal>) -> Result<()>;

    fn continue_to_syscall(&self, thread: ThreadId, signal: Option<Signal>) -> Result<()>;

    fn syscall_info(&self, thread: ThreadId) -> std::result::Result<SyscallInfo, TargetErrno>;

    fn set_registers(&self, thread: ThreadId, registers: Registers) -> Result<()>;

    fn set_options(&self, thread: ThreadId, exit_kill: bool) -> Result<()>;

    fn event_message(&self, thread: ThreadId) -> Result<i64>;

    fn signal_metadata(&self, thread: ThreadId)
    -> std::result::Result<SignalMetadata, TargetErrno>;

    fn request_stop(&self, process: ProcessId, thread: ThreadId) -> Result<()>;

    fn queued_signal(&self, _thread: ThreadId, _signal: Signal) -> Result<bool> {
        Ok(false)
    }

    fn signal_ignored(&self, _process: ProcessId, _thread: ThreadId, _signal: Signal) -> bool {
        false
    }

    fn executable(&self, thread: ThreadId, address: VirtualAddress) -> Result<bool>;

    fn read_debug_register(
        &self,
        thread: ThreadId,
        index: usize,
    ) -> std::result::Result<u64, TargetErrno>;

    fn write_debug_register(
        &self,
        thread: ThreadId,
        index: usize,
        value: u64,
    ) -> std::result::Result<(), TargetErrno>;

    fn install_breakpoint(
        &self,
        thread: ThreadId,
        sites: &mut BTreeMap<VirtualAddress, BreakpointSite>,
        address: VirtualAddress,
        owner: BreakpointOwner,
    ) -> Result<()> {
        install_site(
            sites,
            address,
            owner,
            |word| self.read_word(thread, word),
            |word, value| self.write_word(thread, word, value),
        )
    }

    fn lift_breakpoint(
        &self,
        thread: ThreadId,
        sites: &mut BTreeMap<VirtualAddress, BreakpointSite>,
        address: VirtualAddress,
        lift: Lift,
    ) -> Result<()> {
        lift_site(
            sites,
            address,
            lift,
            |word| self.read_word(thread, word),
            |word, value| self.write_word(thread, word, value),
        )
    }

    fn reinstall_breakpoint(
        &self,
        thread: ThreadId,
        sites: &mut BTreeMap<VirtualAddress, BreakpointSite>,
        address: VirtualAddress,
    ) -> Result<()> {
        reinstall_site(
            sites,
            address,
            |word| self.read_word(thread, word),
            |word, value| self.write_word(thread, word, value),
        )
    }

    fn remove_breakpoint(
        &self,
        thread: ThreadId,
        sites: &mut BTreeMap<VirtualAddress, BreakpointSite>,
        address: VirtualAddress,
    ) -> Result<BreakpointSite> {
        remove_site(
            sites,
            address,
            |word| self.read_word(thread, word),
            |word, value| self.write_word(thread, word, value),
        )
    }

    /// Restores `original` instruction bytes at `address` if memory currently holds
    /// this target's software breakpoint trap (used during fork scrubbing, code-copy
    /// cleanup, and panic release).
    fn restore_trap_bytes(
        &self,
        thread: ThreadId,
        address: VirtualAddress,
        original: crate::arch::SavedTrap,
    ) -> Result<()> {
        let trap = crate::arch::SavedTrap::trap_for(self.target().architecture);
        let len = usize::from(trap.len);
        let base = address.get() & !7;
        let offset = usize::try_from(address.get() - base).unwrap_or(0);
        if offset + len > 8 {
            return Ok(());
        }
        let word = match self.read_memory_word(thread, base) {
            Ok(word) => word,
            Err(MemoryAccessError::Inaccessible) => return Ok(()),
            Err(MemoryAccessError::Fatal(error)) => return Err(error),
            Err(MemoryAccessError::Partial { .. }) => {
                return Err(backend_error(TargetError::System(TargetErrno::EIO)));
            }
        };
        let mut bytes = word.to_ne_bytes();
        let Some(slice) = bytes.get_mut(offset..offset + len) else {
            return Ok(());
        };
        if slice != trap.as_slice() {
            return Ok(());
        }
        slice.copy_from_slice(original.as_slice());
        self.write_word(thread, base, u64::from_ne_bytes(bytes))
    }
}

/// Process spawning, thread/mapping discovery, and debuginfo module loading.
pub trait ProcessDiscovery {
    fn spawn(&self, executable: &Path, options: LaunchOptions) -> Result<ProcessId>;

    fn spawn_waiter(
        &self,
        process: ProcessId,
        messages: mpsc::Sender<ControllerMessage>,
    ) -> Result<Waiter>;

    fn process_threads(&self, process: ProcessId) -> Result<Vec<ThreadId>>;

    fn main_thread(&self, process: ProcessId) -> ThreadId {
        ThreadId::new(process.get())
    }

    fn traced_children(&self, process: ProcessId, thread: ThreadId) -> Vec<ThreadId>;

    fn thread_name(&self, _process: ProcessId, _thread: ThreadId) -> Option<Arc<str>> {
        None
    }

    fn thread_group_id(&self, thread: ThreadId) -> Result<ProcessId>;

    fn process_start_time(&self, process: ProcessId) -> Option<u64>;

    fn tracer_process(&self) -> i32;

    fn allocate_stop_id(&self) -> Result<StopId>;

    fn identify_module(&self, mapping: &ModuleMapping) -> Option<(PathBuf, crate::LoadBias)>;

    fn load_modules(
        &self,
        modules: &[(PathBuf, crate::ModuleImageId)],
        search: &crate::debug_info::DebugFileSearch,
    ) -> Vec<Result<DebugInfo>>;

    fn load_bias(
        &self,
        process: ProcessId,
        executable: &Path,
        image_base: u64,
        identity: FileIdentity,
    ) -> Result<crate::LoadBias>;

    fn module_mappings(&self, _thread: ThreadId) -> Result<ProcessMappings> {
        Ok(ProcessMappings::default())
    }

    /// Optional dynamic-loader notification hook address (e.g., `dyld_image_notifier`
    /// on macOS) used instead of symbol lookup for `_dl_debug_state`.
    fn loader_hook_address(&self, _process: ProcessId) -> Option<VirtualAddress> {
        None
    }

    fn process_program(&self, _process: ProcessId) -> Result<ProcessProgram> {
        Err(backend_error(TargetError::UnsupportedExec(
            "the inferior replaced its program, which this tracer cannot read".to_owned(),
        )))
    }

    #[cfg(debug_assertions)]
    fn inject_waiter_panic(&self) {}
}

/// Managed-runtime launch environment and live inspector/agent hooks.
pub trait RuntimeEnvOps {
    fn agent_files(
        &self,
        _process: ProcessId,
        _library: &[u8],
    ) -> std::result::Result<Box<dyn AgentFiles>, Arc<str>> {
        Err("this target does not support runtime agent files".into())
    }

    fn python_launch(
        &self,
        executable: &Path,
        environment: &mut Vec<(std::ffi::OsString, Option<std::ffi::OsString>)>,
        follows: bool,
    ) -> std::result::Result<Option<crate::control::python_launch::PythonLaunch>, Arc<str>> {
        let _ = (executable, environment, follows);
        Ok(None)
    }

    fn node_launch(
        &self,
        executable: &Path,
        environment: &mut Vec<(std::ffi::OsString, Option<std::ffi::OsString>)>,
        follows: bool,
        tracer: u32,
    ) -> std::result::Result<Option<crate::control::node_launch::NodeLaunch>, Arc<str>> {
        let _ = (executable, environment, follows, tracer);
        Ok(None)
    }

    fn open_inspector_signal(
        &self,
        thread: ThreadId,
        native_handler: u64,
        interrupted: &mut Option<PendingSignal>,
    ) -> std::result::Result<bool, Arc<str>> {
        let _ = (thread, native_handler, interrupted);
        Err(
            "attaching to Node without --inspect is not supported on this target; \
             start Node with --inspect (for example --inspect=127.0.0.1:0)"
                .into(),
        )
    }

    fn loopback_listeners(
        &self,
        process: ProcessId,
    ) -> std::result::Result<Vec<std::net::SocketAddr>, Arc<str>> {
        let _ = process;
        Err("this target has no sockets".into())
    }

    fn loopback_port_occupied_by_other(&self, _process: ProcessId, _port: u16) -> bool {
        false
    }

    fn python_join(
        &self,
        executable: &Path,
        process: ProcessId,
    ) -> std::result::Result<Option<crate::control::python_launch::PythonLaunch>, Arc<str>> {
        let _ = (executable, process);
        Ok(None)
    }
}

/// Composite capability bound for live traced targets (`LinuxPtrace`, `MacosDebugBackend`, `FakeTrace`).
pub trait LiveTraceOps: TargetRead + ControlOps + ProcessDiscovery + RuntimeEnvOps {}
impl<T: TargetRead + ControlOps + ProcessDiscovery + RuntimeEnvOps + ?Sized> LiveTraceOps for T {}

#[must_use]
pub fn is_vanished_tracee(error: &crate::Error) -> bool {
    let crate::Error::Backend(detail) = error else {
        return false;
    };
    detail
        .downcast_ref::<TargetError>()
        .is_some_and(|error| matches!(error, TargetError::System(TargetErrno::ESRCH)))
}

pub use TargetRead as InspectionOps;
