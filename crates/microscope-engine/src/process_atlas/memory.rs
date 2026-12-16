//! Non-intrusive live process memory reader (`process_vm_readv`) implementing [`RuntimeStop`].
//!
//! Used by the sampling profiler, syscall stack unwinder, and V8 code-copy observer.
//! The ptrace debugger never uses this type (it reads through `P: InspectionOps`).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::runtime_model::{self, RuntimeStop};

static NO_POINTERS: BTreeMap<u32, u64> = BTreeMap::new();

/// Lists sorted thread IDs currently present in `/proc/<pid>/task`.
#[must_use]
pub fn process_threads(pid: u32) -> Vec<crate::ThreadId> {
    let mut threads: Vec<crate::ThreadId> = std::fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .map(crate::ThreadId::new)
        .collect();
    threads.sort_unstable();
    threads
}

/// Live-process [`RuntimeStop`] backed by `process_vm_readv` and optional cached TLS/thread-pointer state.
pub struct LiveProcessMemory<'a> {
    pub(crate) pid: u32,
    pub(crate) bias: crate::LoadBias,
    pub(crate) threads: Vec<crate::ThreadId>,
    pub(crate) pointers: &'a BTreeMap<u32, u64>,
    pub(crate) tls: Option<&'a crate::backend::RunningTls>,
    pub(crate) unlearned: RefCell<BTreeSet<u32>>,
    pub(crate) blocks: Option<&'a crate::runtime_model::StopMemory>,
}

/// Compatibility alias matching the original profiler name.
pub type LiveStop<'a> = LiveProcessMemory<'a>;

impl LiveProcessMemory<'static> {
    #[must_use]
    pub fn for_threads(pid: u32, bias: crate::LoadBias) -> Self {
        Self {
            threads: process_threads(pid),
            ..Self::memory(pid, bias)
        }
    }

    #[must_use]
    pub fn for_thread(pid: u32, tid: u32, bias: crate::LoadBias) -> Self {
        Self {
            threads: vec![crate::ThreadId::new(u64::from(tid))],
            ..Self::memory(pid, bias)
        }
    }

    #[must_use]
    pub fn memory(pid: u32, bias: crate::LoadBias) -> Self {
        Self {
            pid,
            bias,
            threads: Vec::new(),
            pointers: &NO_POINTERS,
            tls: None,
            unlearned: RefCell::new(BTreeSet::new()),
            blocks: None,
        }
    }
}

impl<'a> LiveProcessMemory<'a> {
    #[must_use]
    pub fn through<'b>(self, blocks: &'b crate::runtime_model::StopMemory) -> LiveProcessMemory<'b>
    where
        'a: 'b,
    {
        let stop: LiveProcessMemory<'b> = self;
        LiveProcessMemory {
            blocks: Some(blocks),
            ..stop
        }
    }

    #[must_use]
    pub fn for_stopped_thread(
        pid: u32,
        tid: u32,
        pointers: &'a BTreeMap<u32, u64>,
        bias: crate::LoadBias,
    ) -> Self {
        Self {
            pid,
            bias,
            threads: vec![crate::ThreadId::new(u64::from(tid))],
            pointers,
            tls: None,
            unlearned: RefCell::new(BTreeSet::new()),
            blocks: None,
        }
    }

    #[must_use]
    pub const fn with_threads_and_tls(
        pid: u32,
        bias: crate::LoadBias,
        threads: Vec<crate::ThreadId>,
        pointers: &'a BTreeMap<u32, u64>,
        tls: Option<&'a crate::backend::RunningTls>,
    ) -> Self {
        Self {
            pid,
            bias,
            threads,
            pointers,
            tls,
            unlearned: RefCell::new(BTreeSet::new()),
            blocks: None,
        }
    }

    pub fn stack(&self, tid: u32) -> Result<std::ops::Range<u64>, Arc<str>> {
        let mut pointers = Vec::with_capacity(self.threads.len());
        let mut unknown = Vec::new();
        for thread in &self.threads {
            let Ok(other) = u32::try_from(thread.get()) else {
                continue;
            };
            match self.pointers.get(&other) {
                Some(&pointer) => pointers.push((other, pointer)),
                None => unknown.push(other.to_string()),
            }
        }
        if !unknown.is_empty() {
            return Err(format!(
                "the stacks of threads {} are not known, as their thread pointers are not",
                unknown.join(", ")
            )
            .into());
        }
        let others = pointers.iter().filter(|(other, _)| *other != tid);
        if tid == self.pid {
            let highest = others.map(|&(_, pointer)| pointer).max().unwrap_or(0);
            return Ok(highest.saturating_add(1)..u64::MAX);
        }
        let own = pointers
            .iter()
            .find(|(other, _)| *other == tid)
            .map(|&(_, pointer)| pointer)
            .ok_or("its thread pointer is not known")?;
        let below = others
            .map(|&(_, pointer)| pointer)
            .filter(|&pointer| pointer < own)
            .max()
            .unwrap_or(0);
        Ok(below.saturating_add(1)..own)
    }

    pub fn take_unlearned(&self) -> BTreeSet<u32> {
        self.unlearned.take()
    }
}

impl RuntimeStop for LiveProcessMemory<'_> {
    fn runs(&self) -> bool {
        true
    }

    fn target_thread_id(&self, thread: crate::ThreadId) -> Option<runtime_model::TargetThreadId> {
        if self.threads.binary_search(&thread).is_err() {
            return None;
        }
        crate::backend::target_thread_id(self.pid, u32::try_from(thread.get()).ok()?)
    }

    fn target_thread_ids(
        &self,
        threads: &[crate::ThreadId],
    ) -> Vec<(crate::ThreadId, runtime_model::TargetThreadId)> {
        let threads = threads
            .iter()
            .filter(|thread| self.threads.binary_search(thread).is_ok())
            .filter_map(|thread| u32::try_from(thread.get()).ok())
            .collect::<Vec<_>>();
        crate::backend::target_thread_ids(self.pid, &threads)
            .into_iter()
            .map(|(thread, target)| (crate::ThreadId::new(u64::from(thread)), target))
            .collect()
    }

    fn memory(&self) -> Option<&crate::runtime_model::StopMemory> {
        self.blocks
    }

    fn read(&self, address: crate::VirtualAddress, bytes: &mut [u8]) -> bool {
        crate::backend::perf::read_memory(self.pid, address.get(), bytes)
            .is_ok_and(|read| read == bytes.len())
    }

    fn read_each(&self, reads: &mut [(crate::VirtualAddress, &mut [u8])]) -> Vec<bool> {
        crate::backend::perf::read_memory_each(self.pid, reads)
    }

    fn thread_pointer(&self, thread: crate::ThreadId) -> Option<u64> {
        let tid = u32::try_from(thread.get()).ok()?;
        let pointer = self.pointers.get(&tid).copied();
        if pointer.is_none() {
            self.unlearned.borrow_mut().insert(tid);
        }

        pointer
    }

    fn module_thread_local(
        &self,
        thread: crate::ThreadId,
        offset: u64,
    ) -> Result<crate::VirtualAddress, Arc<str>> {
        let tls = self
            .tls
            .ok_or("a live read of memory alone finds no module's thread-local storage")?;
        let pointer = self
            .thread_pointer(thread)
            .ok_or("the thread's thread pointer is unknown")?;
        tls.address(pointer, self.bias, offset)
            .map(crate::VirtualAddress::new)
            .map_err(Arc::from)
    }

    fn instruction(&self, _thread: crate::ThreadId) -> Option<crate::VirtualAddress> {
        None
    }

    fn load_bias(&self) -> crate::LoadBias {
        self.bias
    }

    fn threads(&self) -> Vec<crate::ThreadId> {
        self.threads.clone()
    }
}
