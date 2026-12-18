//! Concrete OS-neutral handle for non-debugger live process memory, thread,
//! and mapping reads (`Pid` on Linux, `Arc<MacosTask>` on macOS).
//!
//! Shared across [`super::LiveProcessMemory`], `profiler::Collector`,
//! `profiler::Jit`, `profiler::tasks::Snapshotter`, and syscall stack unwinding.

use std::io;

use crate::{ThreadId, VirtualAddress};

/// Concrete process handle for live memory, thread, and mapping access.
#[derive(Clone, Debug)]
pub struct ProcessAccess {
    pid: u32,
}

impl ProcessAccess {
    #[must_use]
    pub const fn from_pid(pid: u32) -> Self {
        Self { pid }
    }

    #[must_use]
    pub const fn pid(&self) -> u32 {
        self.pid
    }

    pub fn read_memory(&self, address: u64, buffer: &mut [u8]) -> io::Result<usize> {
        crate::backend::read_process_memory(self.pid, address, buffer)
    }

    #[must_use]
    pub fn read_memory_each(&self, reads: &mut [(VirtualAddress, &mut [u8])]) -> Vec<bool> {
        crate::backend::read_process_memory_each(self.pid, reads)
    }

    pub fn write_memory(&self, address: u64, bytes: &[u8]) -> io::Result<()> {
        crate::backend::write_process_memory(self.pid, address, bytes)
    }

    #[must_use]
    pub fn threads(&self) -> Vec<ThreadId> {
        crate::backend::live_process_threads(self.pid)
    }
}
