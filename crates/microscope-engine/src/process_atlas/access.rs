//! Concrete OS-neutral handle for non-debugger live process memory, thread,
//! and mapping reads (`Pid` on Linux, cached `Arc<MacosTask>` + session
//! `DarwinTidMap` on macOS).
//!
//! Shared across [`super::LiveProcessMemory`], `profiler::Collector`,
//! `profiler::Jit`, `profiler::Interpreted`, `profiler::tasks::Snapshotter`,
//! and syscall stack unwinding without process-global mutable task tables.

use std::io;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use crate::debug_info::DebugInfo;
use crate::model::Tid;
use crate::runtime_model::RuntimeModel;
use crate::target::perf_types::Mapped;
use crate::unwind::code_copies::{PROBE, Proven, Source, compare_bytes, prove};
use crate::{ImageAddress, LoadBias, LoadedModule, ThreadId, VirtualAddress};

/// Session-scoped table of live process handles (`0` bytes on Linux, shared
/// `MacosTask` + `DarwinTidMap` table on macOS).
#[derive(Clone, Debug, Default)]
pub struct ProcessAccessTable(crate::backend::ProcessAccessTable);

impl ProcessAccessTable {
    #[must_use]
    #[allow(
        clippy::missing_const_for_fn,
        reason = "non-const on macOS where ProcessAccessTable allocates a session mutex"
    )]
    pub fn new_session() -> Self {
        Self(crate::backend::ProcessAccessTable::new_session())
    }

    #[must_use]
    pub const fn from_backend(table: crate::backend::ProcessAccessTable) -> Self {
        Self(table)
    }

    #[must_use]
    pub const fn as_backend(&self) -> &crate::backend::ProcessAccessTable {
        &self.0
    }

    #[must_use]
    #[allow(
        clippy::missing_const_for_fn,
        reason = "non-const on macOS where handle clones a session Arc"
    )]
    pub fn access(&self, pid: u32) -> ProcessAccess {
        ProcessAccess(self.0.handle(pid))
    }
}

/// Concrete process handle for live memory, thread, and mapping access.
#[derive(Clone, Debug)]
pub struct ProcessAccess(crate::backend::ProcessHandle);

impl ProcessAccess {
    #[must_use]
    #[allow(
        clippy::missing_const_for_fn,
        reason = "non-const on macOS where ProcessHandle carries session state"
    )]
    pub fn from_pid(pid: u32) -> Self {
        Self(crate::backend::ProcessHandle::from_pid(pid))
    }

    #[must_use]
    pub const fn pid(&self) -> u32 {
        self.0.pid()
    }

    pub fn read_memory(&self, address: u64, buffer: &mut [u8]) -> io::Result<usize> {
        self.0.read_memory(address, buffer)
    }

    #[must_use]
    pub fn read_memory_each(&self, reads: &mut [(VirtualAddress, &mut [u8])]) -> Vec<bool> {
        self.0.read_memory_each(reads)
    }

    pub fn write_memory(&self, address: u64, bytes: &[u8]) -> io::Result<()> {
        self.0.write_memory(address, bytes)
    }

    #[must_use]
    pub fn threads(&self) -> Vec<ThreadId> {
        self.0.threads()
    }

    pub fn running_thread_pointers(&self) -> Result<Vec<(u64, u64)>, String> {
        self.0.running_thread_pointers()
    }

    #[must_use]
    pub fn capture_thread_id(&self, thread: ThreadId) -> Option<u32> {
        self.0.capture_thread_id(thread)
    }

    pub fn mapped_thread_id(&self, host: ThreadId) -> Result<u32, String> {
        self.0.mapped_thread_id(host)
    }

    pub fn mappings(&self) -> io::Result<Vec<Mapped>> {
        self.0.mappings()
    }

    pub fn mapping_at(&self, address: u64) -> io::Result<Option<Mapped>> {
        self.0.mapping_at(address)
    }

    pub fn mappings_at(&self, addresses: &[u64]) -> io::Result<Vec<Mapped>> {
        self.0.mappings_at(addresses)
    }

    #[must_use]
    pub fn attached_threads(&self) -> (Option<String>, Vec<(Tid, Option<String>)>) {
        self.0.attached_threads()
    }

    #[must_use]
    pub fn mapped_executable_paths(&self) -> Vec<PathBuf> {
        self.0.mapped_executable_paths()
    }

    #[must_use]
    pub fn program_bias(&self) -> Option<LoadBias> {
        self.0.program_bias()
    }

    #[must_use]
    pub fn copy_of_memory<K: Copy>(
        &self,
        range: &Range<u64>,
        sources: &[Source<'_, K>],
    ) -> Option<Proven<K, ()>> {
        const CHUNK: usize = 256 * 1024;

        let mut read = |address: u64, length: usize| {
            let mut bytes = vec![0; length];
            let n = self.read_memory(address, &mut bytes).ok()?;
            bytes.truncate(n);
            Some(bytes)
        };
        let mut probe = |address| {
            let mut bytes = [0; PROBE];
            (self.read_memory(address, &mut bytes).ok()? == PROBE).then_some(bytes)
        };
        let mut compare =
            |source, copy, limit| (compare_bytes(&mut read, source, copy, limit, CHUNK), ());
        prove(range, sources, &mut probe, &mut compare)
    }

    #[must_use]
    pub fn stored_code_of(
        &self,
        keepers: &[Arc<dyn RuntimeModel>],
        loaded: LoadedModule,
        mapped: Range<u64>,
    ) -> Vec<(ImageAddress, ImageAddress)> {
        if keepers.is_empty() {
            return Vec::new();
        }
        let stop = super::LiveProcessMemory::with_access(self.clone(), loaded.load_bias);
        keepers
            .iter()
            .filter_map(|model| model.jit_code())
            .flat_map(|jit| jit.process_code(&stop))
            .filter(|range| mapped.start <= range.start.get() && range.end.get() <= mapped.end)
            .map(|range| {
                (
                    loaded.load_bias.wrapping_unload(range.start),
                    loaded.load_bias.wrapping_unload(range.end),
                )
            })
            .collect()
    }

    #[must_use]
    pub fn stored_code(
        &self,
        info: &DebugInfo,
        loaded: LoadedModule,
        mapped: Range<u64>,
    ) -> Vec<(ImageAddress, ImageAddress)> {
        self.stored_code_of(&crate::backend::code_keepers(info), loaded, mapped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_access_reads_own_memory_threads_and_mappings_via_session_table() {
        let table = ProcessAccessTable::new_session();
        let access = table.access(std::process::id());
        assert_eq!(access.pid(), std::process::id());

        let sentinel = 0x0123_4567_89ab_cdef_u64;
        let addr = (&raw const sentinel) as usize as u64;
        let mut buf = [0_u8; 8];
        let n = access.read_memory(addr, &mut buf).expect("read sentinel");
        assert_eq!(n, 8);
        assert_eq!(u64::from_le_bytes(buf), sentinel);

        assert!(!access.threads().is_empty());
        let mappings = access.mappings().expect("own mappings");
        assert!(!mappings.is_empty());
        assert!(mappings.iter().any(|m| m.executable));

        // Non-existent PID returns ESRCH across platforms.
        let dead = table.access(u32::MAX);
        let err = dead
            .read_memory(addr, &mut buf)
            .expect_err("non-existent pid should fail");
        assert!(crate::backend::is_esrch(&err), "unexpected error: {err:?}");
    }
}
