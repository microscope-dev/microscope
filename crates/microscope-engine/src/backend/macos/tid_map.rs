//! Leader-aligned mapping from Darwin 64-bit `thread_id`s to compact 32-bit
//! capture [`Tid`]s, shared across Phase 5 sampling (`SamplerSession`) and
//! Phase 8 syscall tracing (`SyscallBreakerHandler`).
//!
//! - The first / leader thread of `pid` maps to `Tid::new(pid)` so capture
//!   invariants (`pid.leader()`) hold identically to Linux.
//! - Every secondary thread maps to `Tid::new(0x8000_0000 | seq)` with a
//!   monotonically assigned sequence number, never colliding with BSD PIDs.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use crate::model::Tid;

static LIVE_TID_MAPS: OnceLock<Mutex<BTreeMap<u32, Weak<DarwinTidMap>>>> = OnceLock::new();

/// Registers the shared [`DarwinTidMap`] for `pid` so concurrent Phase 5
/// sampling (`SamplerSession`) and Phase 8 syscall tracing
/// (`SyscallBreakerHandler`) emit identical leader-aligned 32-bit [`Tid`]s.
pub fn register_tid_map(pid: u32, map: &Arc<DarwinTidMap>) {
    let table = LIVE_TID_MAPS.get_or_init(|| Mutex::new(BTreeMap::new()));
    if let Ok(mut guard) = table.lock() {
        guard.retain(|_, weak| weak.strong_count() > 0);
        guard.insert(pid, Arc::downgrade(map));
    }
}

/// Looks up a live [`DarwinTidMap`] previously registered for `pid`.
#[must_use]
pub fn lookup_tid_map(pid: u32) -> Option<Arc<DarwinTidMap>> {
    let table = LIVE_TID_MAPS.get_or_init(|| Mutex::new(BTreeMap::new()));
    table.lock().ok()?.get(&pid).and_then(Weak::upgrade)
}

const SECONDARY_BIT: u32 = 0x8000_0000;

#[derive(Debug, Default)]
struct Inner {
    by_darwin_tid: BTreeMap<u64, Tid>,
    leaders: BTreeMap<u32, u64>,
    next_seq: u32,
}

/// Thread-safe leader-aligned mapper from Darwin 64-bit `thread_id` -> `Tid(u32)`.
#[derive(Debug, Default)]
pub struct DarwinTidMap {
    inner: Mutex<Inner>,
}

impl DarwinTidMap {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Maps `(pid, darwin_tid)` to a stable 32-bit capture `Tid`.
    ///
    /// The first thread registered for `pid` (or one explicitly marked
    /// `is_leader = true` before any other thread claims `pid`) receives
    /// `Tid::new(pid)`. All subsequent threads receive `Tid::new(0x8000_0000 | seq)`.
    #[must_use]
    pub fn map(&self, pid: u32, darwin_tid: u64, is_leader: bool) -> Tid {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(&tid) = guard.by_darwin_tid.get(&darwin_tid) {
            return tid;
        }
        let assigned = if !guard.leaders.contains_key(&pid) && (is_leader || darwin_tid != 0) {
            guard.leaders.insert(pid, darwin_tid);
            Tid::new(pid)
        } else {
            guard.next_seq = guard.next_seq.wrapping_add(1) & !SECONDARY_BIT;
            if guard.next_seq == 0 {
                guard.next_seq = 1;
            }
            Tid::new(SECONDARY_BIT | guard.next_seq)
        };
        guard.by_darwin_tid.insert(darwin_tid, assigned);
        assigned
    }

    /// Looks up a previously mapped Darwin `thread_id` without allocating.
    #[must_use]
    pub fn get(&self, darwin_tid: u64) -> Option<Tid> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.by_darwin_tid.get(&darwin_tid).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_leader_to_pid_and_secondaries_with_high_bit() {
        let map = DarwinTidMap::new();
        assert_eq!(map.map(1234, 0x10_0001, true), Tid::new(1234));
        assert_eq!(map.map(1234, 0x10_0001, false), Tid::new(1234));
        let t2 = map.map(1234, 0x10_0002, false);
        let t3 = map.map(1234, 0x10_0003, false);
        assert_ne!(t2, Tid::new(1234));
        assert_ne!(t2, t3);
        assert!(t2.get() & SECONDARY_BIT != 0);
        assert!(t3.get() & SECONDARY_BIT != 0);
        assert_eq!(map.get(0x10_0002), Some(t2));
    }
}
