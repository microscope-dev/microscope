//! Coordinates `waitpid(-1)` reaping between the tracer and other in-process child owners.
//!
//! Because `waitpid(-1)` can reap any child of this process, `REAPED` lets callers register
//! watched children so their exit status is handed back if the waiter thread reaps them
//! first, and hold a child so its owner does not reap it while the debugger still needs it.

use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Debug)]
struct Watched {
    pid: u32,

    status: Option<i32>,

    holds: u32,

    #[cfg(test)]
    waiters: u32,
}

pub struct Reaped {
    watched: Mutex<Vec<Watched>>,
    changed: Condvar,
}

pub static REAPED: Reaped = Reaped::new();

#[must_use = "the hold ends when it is dropped"]
pub struct Hold<'a> {
    reaped: &'a Reaped,
    pid: u32,
}

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        let mut watched = self.reaped.lock();
        if let Some(entry) = watched.iter_mut().find(|known| known.pid == self.pid) {
            debug_assert!(entry.holds > 0, "child {} was released unheld", self.pid);
            entry.holds = entry.holds.saturating_sub(1);
            if entry.holds == 0 {
                self.reaped.changed.notify_all();
            }
        }
    }
}

impl Reaped {
    pub const fn new() -> Self {
        Self {
            watched: Mutex::new(Vec::new()),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Watched>> {
        self.watched
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn watch(&self, pid: u32) {
        let mut watched = self.lock();
        debug_assert!(
            watched.iter().all(|known| known.pid != pid),
            "child {pid} is watched twice"
        );
        watched.push(Watched {
            pid,
            status: None,
            holds: 0,
            #[cfg(test)]
            waiters: 0,
        });
    }

    pub fn hold(&self, pid: u32) -> Hold<'_> {
        if let Some(watched) = self.lock().iter_mut().find(|known| known.pid == pid) {
            watched.holds += 1;
        }

        Hold { reaped: self, pid }
    }

    pub fn wait_unheld(&self, pid: u32) {
        let mut watched = self.lock();
        #[cfg(test)]
        if let Some(entry) = watched.iter_mut().find(|known| known.pid == pid) {
            entry.waiters += 1;
            self.changed.notify_all();
        }
        while watched
            .iter()
            .any(|known| known.pid == pid && known.holds > 0)
        {
            watched = self
                .changed
                .wait(watched)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        #[cfg(test)]
        if let Some(entry) = watched.iter_mut().find(|known| known.pid == pid) {
            entry.waiters = entry.waiters.saturating_sub(1);
        }
        drop(watched);
    }

    pub fn leave(&self, pid: u32, status: i32) {
        let mut watched = self.lock();
        if let Some(entry) = watched.iter_mut().find(|known| known.pid == pid) {
            entry.status = Some(status);
            self.changed.notify_all();
        }
    }

    pub fn forget(&self, pid: u32) {
        self.lock().retain(|known| known.pid != pid);
        self.changed.notify_all();
    }

    pub fn take(&self, pid: u32, patience: Duration) -> Option<i32> {
        let deadline = Instant::now() + patience;
        let mut watched = self.lock();
        #[cfg(test)]
        if let Some(entry) = watched.iter_mut().find(|known| known.pid == pid) {
            entry.waiters += 1;
            self.changed.notify_all();
        }

        loop {
            let position = watched.iter().position(|known| known.pid == pid);
            let status = position
                .and_then(|position| watched.get(position))
                .and_then(|known| known.status);
            let remaining = deadline.saturating_duration_since(Instant::now());
            if status.is_some() || remaining.is_zero() {
                if let Some(position) = position {
                    watched.swap_remove(position);
                }
                return status;
            }

            let (guard, _) = self
                .changed
                .wait_timeout(watched, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            watched = guard;
        }
    }

    #[cfg(test)]
    fn wait_for_waiter(&self, pid: u32) {
        let mut watched = self.lock();
        while !watched
            .iter()
            .any(|known| known.pid == pid && known.waiters > 0)
        {
            watched = self
                .changed
                .wait(watched)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        drop(watched);
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::Reaped;

    #[test]
    fn a_status_left_for_a_watched_child_is_taken_once() {
        let reaped = Reaped::new();
        reaped.watch(7);
        reaped.leave(8, 0);

        let left = std::thread::scope(|scope| {
            let owner = scope.spawn(|| reaped.take(7, Duration::from_secs(20)));
            reaped.wait_for_waiter(7);
            reaped.leave(7, 0x0100);
            owner.join().expect("the owner")
        });

        assert_eq!(left, Some(0x0100));
        assert_eq!(reaped.take(7, Duration::ZERO), None);
        assert_eq!(reaped.take(8, Duration::ZERO), None);

        reaped.watch(9);
        reaped.forget(9);
        reaped.leave(9, 0);
        assert_eq!(reaped.take(9, Duration::ZERO), None);
    }

    #[test]
    fn an_owner_waits_out_every_hold() {
        let reaped = Reaped::new();
        reaped.watch(7);
        let first = reaped.hold(7);
        let second = reaped.hold(7);
        drop(reaped.hold(8));

        let (released, last) = std::thread::scope(|scope| {
            let owner = scope.spawn(|| {
                reaped.wait_unheld(7);
                Instant::now()
            });
            reaped.wait_for_waiter(7);
            drop(first);
            assert!(
                !owner.is_finished(),
                "the owner must stay blocked while the second hold is active"
            );
            let last = Instant::now();
            drop(second);
            (owner.join().expect("the owner"), last)
        });

        assert!(released >= last, "the owner reaped a held child");
        reaped.wait_unheld(8);
    }
}
