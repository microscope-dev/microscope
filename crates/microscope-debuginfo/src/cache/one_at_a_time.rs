//! Per-key serialization gate used to prevent duplicate concurrent loads of the
//! same binary before the first load populates the cache.

use std::collections::HashSet;
use std::hash::Hash;
use std::sync::{Condvar, Mutex, PoisonError};

pub struct OneAtATime<K> {
    running: Mutex<HashSet<K>>,
    finished: Condvar,
}

impl<K> std::fmt::Debug for OneAtATime<K> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("OneAtATime").finish_non_exhaustive()
    }
}

impl<K: Eq + Hash + Clone> OneAtATime<K> {
    pub fn new() -> Self {
        Self {
            running: Mutex::new(HashSet::new()),
            finished: Condvar::new(),
        }
    }

    pub fn run<T>(&self, key: K, work: impl FnOnce() -> T) -> T {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        while running.contains(&key) {
            running = self
                .finished
                .wait(running)
                .unwrap_or_else(PoisonError::into_inner);
        }

        running.insert(key.clone());
        drop(running);

        let _done = Done { runs: self, key };
        work()
    }
}

struct Done<'a, K: Eq + Hash> {
    runs: &'a OneAtATime<K>,
    key: K,
}

impl<K: Eq + Hash> Drop for Done<'_, K> {
    fn drop(&mut self) {
        let removed = self
            .runs
            .running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
        debug_assert!(removed, "a finished run held its key");
        self.runs.finished.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    use super::OneAtATime;

    #[test]
    fn same_key_serializes_and_releases_on_panic() {
        let gate = Arc::new(OneAtATime::new());
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let start = Arc::new(Barrier::new(4));

        std::thread::scope(|scope| {
            for _ in 0..4 {
                let (gate, active, max_active, start) = (
                    Arc::clone(&gate),
                    Arc::clone(&active),
                    Arc::clone(&max_active),
                    Arc::clone(&start),
                );
                scope.spawn(move || {
                    start.wait();
                    gate.run(1_u32, || {
                        let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                        max_active.fetch_max(now, Ordering::SeqCst);
                        std::thread::yield_now();
                        active.fetch_sub(1, Ordering::SeqCst);
                    });
                });
            }
        });
        assert_eq!(max_active.load(Ordering::SeqCst), 1);

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            gate.run(2_u32, || panic!("boom"));
        }));
        assert!(panicked.is_err());
        assert_eq!(gate.run(2_u32, || 42), 42);
    }
}
