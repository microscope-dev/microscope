//! Phase 2 skeleton for [`MacosDebugBackend`] implementing the four OS-neutral
//! target traits (`TargetRead`, `ControlOps`, `ProcessDiscovery`, `RuntimeEnvOps`).
//!
//! Replaced by the full Mach `task_for_pid` / `MachExceptionSession` debugger
//! backend in Phase 4.

use std::path::{Path, PathBuf};

use tokio::sync::mpsc;

use super::LIVE_DEBUG_UNAVAILABLE;
use crate::arch::Registers;
use crate::backend::{ControllerMessage, FileIdentity};
use crate::debug_info::DebugInfo;
use crate::inspect::allocate_stop_id;
use crate::protocol::{LaunchOptions, StopId};
use crate::target::errno::TargetErrno;
use crate::target::events::{SignalMetadata, SyscallInfo, WaitEvent};
use crate::target::signals::Signal;
use crate::target::traits::{
    ControlOps, ModuleMapping, ProcessDiscovery, RuntimeEnvOps, TargetRead, Waiter,
};
use crate::{
    Error, LoadBias, ModuleImageId, ProcessId, Result, TargetDescription, ThreadId, VirtualAddress,
};

pub struct MacosDebugBackend;

impl MacosDebugBackend {
    pub fn open() -> Result<Self> {
        Err(Error::internal(LIVE_DEBUG_UNAVAILABLE))
    }
}

fn unsupported<T>() -> Result<T> {
    Err(Error::internal(LIVE_DEBUG_UNAVAILABLE))
}

impl TargetRead for MacosDebugBackend {
    fn target(&self) -> TargetDescription {
        TargetDescription::AARCH64_MACOS
    }

    fn read_word(&self, _thread: ThreadId, _address: u64) -> Result<u64> {
        unsupported()
    }

    fn registers(&self, _thread: ThreadId) -> Result<Registers> {
        unsupported()
    }
}

impl ControlOps for MacosDebugBackend {
    fn seize(&self, _thread: ThreadId, _exit_kill: bool) -> Result<bool> {
        unsupported()
    }

    fn interrupt(&self, _thread: ThreadId) -> Result<bool> {
        unsupported()
    }

    fn detach(&self, _thread: ThreadId, _signal: Option<Signal>) -> Result<bool> {
        unsupported()
    }

    fn kill(&self, _process: ProcessId, _signal: Signal) -> Result<()> {
        unsupported()
    }

    fn reap(&self, _process: ProcessId) -> Result<()> {
        unsupported()
    }

    fn wait_status(&self, _thread: ThreadId) -> std::result::Result<WaitEvent, TargetErrno> {
        Err(TargetErrno::EPERM)
    }

    fn write_word(&self, _thread: ThreadId, _address: u64, _value: u64) -> Result<()> {
        unsupported()
    }

    fn continue_execution(&self, _thread: ThreadId, _signal: Option<Signal>) -> Result<()> {
        unsupported()
    }

    fn continue_during_shutdown(&self, _thread: ThreadId) -> Result<()> {
        unsupported()
    }

    fn step(&self, _thread: ThreadId, _signal: Option<Signal>) -> Result<()> {
        unsupported()
    }

    fn continue_to_syscall(&self, _thread: ThreadId, _signal: Option<Signal>) -> Result<()> {
        unsupported()
    }

    fn syscall_info(&self, _thread: ThreadId) -> std::result::Result<SyscallInfo, TargetErrno> {
        Err(TargetErrno::EPERM)
    }

    fn set_registers(&self, _thread: ThreadId, _registers: Registers) -> Result<()> {
        unsupported()
    }

    fn set_options(&self, _thread: ThreadId, _exit_kill: bool) -> Result<()> {
        unsupported()
    }

    fn event_message(&self, _thread: ThreadId) -> Result<i64> {
        unsupported()
    }

    fn signal_metadata(
        &self,
        _thread: ThreadId,
    ) -> std::result::Result<SignalMetadata, TargetErrno> {
        Err(TargetErrno::EPERM)
    }

    fn request_stop(&self, _process: ProcessId, _thread: ThreadId) -> Result<()> {
        unsupported()
    }

    fn executable(&self, _thread: ThreadId, _address: VirtualAddress) -> Result<bool> {
        unsupported()
    }

    fn read_debug_register(
        &self,
        _thread: ThreadId,
        _index: usize,
    ) -> std::result::Result<u64, TargetErrno> {
        Err(TargetErrno::EPERM)
    }

    fn write_debug_register(
        &self,
        _thread: ThreadId,
        _index: usize,
        _value: u64,
    ) -> std::result::Result<(), TargetErrno> {
        Err(TargetErrno::EPERM)
    }
}

impl ProcessDiscovery for MacosDebugBackend {
    fn spawn(&self, _executable: &Path, _options: LaunchOptions) -> Result<ProcessId> {
        unsupported()
    }

    fn spawn_waiter(
        &self,
        _process: ProcessId,
        _messages: mpsc::Sender<ControllerMessage>,
    ) -> Result<Waiter> {
        unsupported()
    }

    fn process_threads(&self, _process: ProcessId) -> Result<Vec<ThreadId>> {
        unsupported()
    }

    fn traced_children(&self, _process: ProcessId, _thread: ThreadId) -> Vec<ThreadId> {
        Vec::new()
    }

    fn thread_group_id(&self, _thread: ThreadId) -> Result<ProcessId> {
        unsupported()
    }

    fn process_start_time(&self, process: ProcessId) -> Option<u64> {
        i32::try_from(process.get())
            .ok()
            .and_then(super::sys::process_start_time)
    }

    fn tracer_process(&self) -> i32 {
        i32::try_from(std::process::id()).unwrap_or(0)
    }

    fn allocate_stop_id(&self) -> Result<StopId> {
        allocate_stop_id()
    }

    fn identify_module(&self, _mapping: &ModuleMapping) -> Option<(PathBuf, LoadBias)> {
        None
    }

    fn load_modules(
        &self,
        _modules: &[(PathBuf, ModuleImageId)],
        _search: &crate::debug_info::DebugFileSearch,
    ) -> Vec<Result<DebugInfo>> {
        Vec::new()
    }

    fn load_bias(
        &self,
        _process: ProcessId,
        _executable: &Path,
        _image_base: u64,
        _identity: FileIdentity,
    ) -> Result<LoadBias> {
        unsupported()
    }
}

impl RuntimeEnvOps for MacosDebugBackend {
    fn python_launch(
        &self,
        executable: &Path,
        environment: &mut Vec<(std::ffi::OsString, Option<std::ffi::OsString>)>,
        follows: bool,
    ) -> std::result::Result<Option<crate::control::python_launch::PythonLaunch>, std::sync::Arc<str>>
    {
        crate::control::python_launch::PythonLaunch::prepare(executable, environment, follows)
    }

    fn node_launch(
        &self,
        executable: &Path,
        environment: &mut Vec<(std::ffi::OsString, Option<std::ffi::OsString>)>,
        follows: bool,
        tracer: u32,
    ) -> std::result::Result<Option<crate::control::node_launch::NodeLaunch>, std::sync::Arc<str>>
    {
        crate::control::node_launch::NodeLaunch::prepare(executable, environment, follows, tracer)
    }

    fn loopback_listeners(
        &self,
        process: ProcessId,
    ) -> std::result::Result<Vec<std::net::SocketAddr>, std::sync::Arc<str>> {
        crate::backend::loopback_listeners(process)
    }

    fn python_join(
        &self,
        executable: &Path,
        process: ProcessId,
    ) -> std::result::Result<Option<crate::control::python_launch::PythonLaunch>, std::sync::Arc<str>>
    {
        crate::control::python_launch::PythonLaunch::join(executable, process)
    }
}
