//! Bounded-lookahead parallel scheduler with deterministic in-order commit.
//!
//! Runs DWARF unit-group walks concurrently while committing results strictly in
//! index order so output IDs are reproducible regardless of thread scheduling.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};

pub trait Add<W> {
    fn add(&mut self, walk: Option<W>) -> bool;
}

/// Coordinates parallel group walks with a sliding commit window.
///
/// `window` caps how far ahead of `adding.next` workers may run to bound peak
/// memory; `AbandonOnUnwind` wakes blocked workers if any thread panics.
pub struct InOrder<'g, W, A> {
    order: &'g [usize],

    members: &'g [Vec<usize>],
    adding: Mutex<Adding<A>>,

    finished: Mutex<BTreeMap<usize, Option<W>>>,
    abandoned: AtomicBool,
    claimed: AtomicUsize,
    window: Window,
}

struct Adding<A> {
    next: usize,
    adder: A,
}

impl<'g, W, A: Add<W>> InOrder<'g, W, A> {
    pub fn new(order: &'g [usize], members: &'g [Vec<usize>], adder: A, ahead: usize) -> Self {
        debug_assert!(ahead > 0, "a walk window of no units waits forever");
        debug_assert!(
            order.iter().all(|&group| group < members.len()),
            "a group in the order is past the {} groups",
            members.len(),
        );
        Self {
            order,
            members,
            adding: Mutex::new(Adding { next: 0, adder }),
            finished: Mutex::new(BTreeMap::new()),
            abandoned: AtomicBool::new(false),
            claimed: AtomicUsize::new(0),
            window: Window {
                added: Mutex::new(0),
                progress: Condvar::new(),
                ahead,
            },
        }
    }

    pub fn work(&self, walk: impl Fn(usize, &[usize]) -> Vec<(usize, Option<W>)>) {
        let _unwinding = AbandonOnUnwind(self);
        while let Some(&group) = self.order.get(self.claimed.fetch_add(1, Ordering::Relaxed)) {
            self.window.enter(group, &self.abandoned);

            #[expect(
                clippy::indexing_slicing,
                reason = "`order` names groups `members` lists, which `Self::new` asserts"
            )]
            let units = &self.members[group];
            let walks = if self.abandoned.load(Ordering::Relaxed) {
                units.iter().map(|&unit| (unit, None)).collect()
            } else {
                walk(group, units)
            };

            self.finished
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(walks);
            self.add_ready();
        }
    }

    fn abandon(&self) {
        self.abandoned.store(true, Ordering::Relaxed);

        drop(
            self.window
                .added
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        );
        self.window.progress.notify_all();
    }

    pub fn into_parts(self) -> (usize, A) {
        let adding = self
            .adding
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        (adding.next, adding.adder)
    }

    fn add_ready(&self) {
        while let Ok(mut adding) = self.adding.try_lock() {
            loop {
                let next = adding.next;
                let Some(walk) = self
                    .finished
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&next)
                else {
                    break;
                };

                adding.next += 1;
                if !adding.adder.add(walk) {
                    self.abandoned.store(true, Ordering::Relaxed);
                }
            }

            let next = adding.next;
            self.window.advance(next);
            drop(adding);
            if !self
                .finished
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains_key(&next)
            {
                break;
            }
        }
    }
}

struct AbandonOnUnwind<'a, 'g, W, A: Add<W>>(&'a InOrder<'g, W, A>);

impl<W, A: Add<W>> Drop for AbandonOnUnwind<'_, '_, W, A> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.abandon();
        }
    }
}

struct Window {
    added: Mutex<usize>,
    progress: Condvar,
    ahead: usize,
}

impl Window {
    fn enter(&self, group: usize, abandoned: &AtomicBool) {
        let mut added = self.added.lock().unwrap_or_else(PoisonError::into_inner);
        while group >= added.saturating_add(self.ahead) && !abandoned.load(Ordering::Relaxed) {
            added = self
                .progress
                .wait(added)
                .unwrap_or_else(PoisonError::into_inner);
        }

        drop(added);
    }

    fn advance(&self, next: usize) {
        *self.added.lock().unwrap_or_else(PoisonError::into_inner) = next;
        self.progress.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::{Add, InOrder};

    struct Collect {
        stop_after: Option<usize>,
        items: Vec<Option<usize>>,
    }

    impl Add<usize> for Collect {
        fn add(&mut self, walk: Option<usize>) -> bool {
            self.items.push(walk);
            self.stop_after.is_none_or(|limit| self.items.len() < limit)
        }
    }

    #[test]
    fn commits_groups_in_index_order_under_bounded_window() {
        let members: Vec<Vec<usize>> = (0..12).map(|index| vec![index]).collect();
        let order: Vec<usize> = (0..12).collect();
        let scheduler = InOrder::new(
            &order,
            &members,
            Collect {
                stop_after: None,
                items: Vec::new(),
            },
            3,
        );

        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    scheduler.work(|group, units| {
                        for _ in 0..(12 - group) {
                            std::thread::yield_now();
                        }
                        units.iter().map(|&unit| (unit, Some(group * 10))).collect()
                    });
                });
            }
        });

        let (next, collected) = scheduler.into_parts();
        assert_eq!(next, 12);
        let expected: Vec<Option<usize>> = (0..12).map(|group| Some(group * 10)).collect();
        assert_eq!(collected.items, expected);
    }

    #[test]
    fn panic_in_one_worker_unblocks_waiters_and_abandons() {
        let members: Vec<Vec<usize>> = (0..6).map(|index| vec![index]).collect();
        let order: Vec<usize> = (0..6).collect();
        let scheduler = InOrder::new(
            &order,
            &members,
            Collect {
                stop_after: None,
                items: Vec::new(),
            },
            1,
        );

        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..3 {
                handles.push(scope.spawn(|| {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        scheduler.work(|group, units| {
                            assert!(group != 0, "simulated worker failure");
                            units.iter().map(|&unit| (unit, Some(unit))).collect()
                        });
                    }));
                }));
            }
            for handle in handles {
                handle.join().expect("worker joined without deadlock");
            }
        });
    }
}
