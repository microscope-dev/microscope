//! Cross-process `fcntl` lock budget (`MICROSCOPE_RING_LEASE_DIR`) for `perf_event` locked-memory quota.
//!
//! Partitions `perf_event_mlock_kb` * online CPUs + `RLIMIT_MEMLOCK` across concurrent test
//! processes so parallel perf tests do not fail with `EPERM` from exhausting the user's mlock limit.
//! Rings that fit in a process's own `RLIMIT_MEMLOCK` need no share of that pool.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wanted {
    Try,

    Wait,

    Beside,
}

mod imp {
    use std::fs::File;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
    use std::time::{Duration, Instant};

    use nix::fcntl::{FcntlArg, fcntl};
    use nix::libc;

    use super::Wanted;

    const ENV: &str = "MICROSCOPE_RING_LEASE_DIR";

    const SLOTS: usize = 256;

    const MOST_WAIT: Duration = Duration::from_secs(20);

    const RETRY: Duration = Duration::from_millis(20);

    #[derive(Debug)]
    pub struct Lease {
        files: Option<Arc<Files>>,
        slots: Vec<usize>,
        own: usize,
    }

    /// Bytes of this process's own `RLIMIT_MEMLOCK` that leases hold.
    static OWN: AtomicUsize = AtomicUsize::new(0);

    fn lease_dir() -> Option<&'static Path> {
        static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
        DIR.get_or_init(|| {
            std::env::var_os(ENV)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
        })
        .as_deref()
    }

    /// Takes `bytes` of this process's own locked-memory limit when ring leasing is active.
    /// The kernel charges rings past the user's perf budget to that limit, so they map whatever
    /// other processes hold.
    pub fn own(bytes: usize) -> Option<Lease> {
        lease_dir()?;
        own_limit(bytes)
    }

    fn own_limit(bytes: usize) -> Option<Lease> {
        let (limit, _) =
            nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_MEMLOCK).ok()?;
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        OWN.try_update(Ordering::AcqRel, Ordering::Acquire, |held| {
            held.checked_add(bytes).filter(|&total| total <= limit)
        })
        .ok()?;
        Some(Lease {
            files: None,
            slots: Vec::new(),
            own: bytes,
        })
    }

    #[derive(Debug)]
    pub struct Pool {
        files: Arc<Files>,
        unit: usize,
    }

    #[derive(Debug)]
    struct Files {
        taking: File,

        slots: Mutex<Vec<(File, bool)>>,
        released: Condvar,
        #[cfg(test)]
        waiters: Mutex<usize>,
        #[cfg(test)]
        waiter_joined: Condvar,
    }

    pub fn take(bytes: usize, wanted: Wanted) -> Option<Lease> {
        static POOL: OnceLock<Option<Pool>> = OnceLock::new();
        let pool = POOL.get_or_init(|| {
            let directory = lease_dir()?;
            let pool = Pool::new(directory, user_ring_bytes()?);
            #[cfg_attr(
                not(debug_assertions),
                expect(unused_variables, reason = "only recorded")
            )]
            if let Err(error) = &pool {
                record!("perf: no ring lease pool: {error}");
            }
            pool.ok()
        });

        let nothing = || Lease {
            files: None,
            slots: Vec::new(),
            own: 0,
        };
        let Some(pool) = pool else {
            return Some(nothing());
        };
        let lease = pool.take(bytes, wanted, MOST_WAIT);
        if lease.is_none() && wanted != Wanted::Try {
            record!("perf: no ring lease of {bytes} bytes ({wanted:?})");
            return Some(nothing());
        }
        lease
    }

    fn user_ring_bytes() -> Option<usize> {
        let kib: usize = std::fs::read_to_string("/proc/sys/kernel/perf_event_mlock_kb")
            .ok()?
            .trim()
            .parse()
            .ok()?;
        let cpus = super::super::online_cpus().ok()?.len();
        let (limit, _) =
            nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_MEMLOCK).ok()?;
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        Some(
            kib.saturating_mul(1024)
                .saturating_mul(cpus)
                .saturating_add(limit),
        )
    }

    impl Pool {
        pub fn new(directory: &Path, bytes: usize) -> std::io::Result<Self> {
            std::fs::create_dir_all(directory)?;
            let slots = (0..SLOTS)
                .map(|slot| {
                    File::create(directory.join(format!("slot-{slot:03}")))
                        .map(|file| (file, false))
                })
                .collect::<std::io::Result<_>>()?;
            let files = Files {
                taking: File::create(directory.join("taking"))?,
                slots: Mutex::new(slots),
                released: Condvar::new(),
                #[cfg(test)]
                waiters: Mutex::new(0),
                #[cfg(test)]
                waiter_joined: Condvar::new(),
            };

            Ok(Self {
                files: Arc::new(files),
                unit: bytes.div_ceil(SLOTS).max(1),
            })
        }

        pub fn take(&self, bytes: usize, wanted: Wanted, most: Duration) -> Option<Lease> {
            let needed = bytes.div_ceil(self.unit);
            if needed > SLOTS && wanted != Wanted::Wait {
                return None;
            }

            let deadline = Instant::now() + most;
            loop {
                if let Ok(Some(slots)) = self.try_take(needed) {
                    return Some(Lease {
                        files: Some(Arc::clone(&self.files)),
                        slots,
                        own: 0,
                    });
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if wanted != Wanted::Wait || remaining.is_zero() {
                    return None;
                }

                #[cfg(test)]
                {
                    let mut waiters = self
                        .files
                        .waiters
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    *waiters += 1;
                    drop(waiters);
                    self.files.waiter_joined.notify_all();
                }

                let _ = self.files.released.wait_timeout(
                    self.files
                        .slots
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner),
                    RETRY.min(remaining),
                );

                #[cfg(test)]
                {
                    let mut waiters = self
                        .files
                        .waiters
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    *waiters = waiters.saturating_sub(1);
                }
            }
        }

        fn try_take(&self, needed: usize) -> std::io::Result<Option<Vec<usize>>> {
            let files = &*self.files;
            let mut slots = files.slots.lock().unwrap_or_else(PoisonError::into_inner);
            lock(&files.taking, libc::F_WRLCK, true)?;
            let mut taken = Vec::with_capacity(needed);
            for (slot, (file, held)) in slots.iter_mut().enumerate() {
                if taken.len() == needed {
                    break;
                }

                if !*held && lock(file, libc::F_WRLCK, false).is_ok() {
                    *held = true;
                    taken.push(slot);
                }
            }

            let enough = taken.len() == needed;
            if !enough {
                let_go(&mut slots, &taken);
            }

            drop(slots);
            lock(&files.taking, libc::F_UNLCK, false)?;
            Ok(enough.then_some(taken))
        }
    }

    impl Drop for Lease {
        fn drop(&mut self) {
            OWN.fetch_sub(self.own, Ordering::AcqRel);
            if let Some(files) = &self.files {
                let_go(
                    &mut files.slots.lock().unwrap_or_else(PoisonError::into_inner),
                    &self.slots,
                );
                files.released.notify_all();
            }
        }
    }

    fn let_go(slots: &mut [(File, bool)], taken: &[usize]) {
        for &slot in taken {
            if let Some((file, held)) = slots.get_mut(slot) {
                let _ = lock(file, libc::F_UNLCK, false);
                *held = false;
            }
        }
    }

    fn lock(file: &File, kind: libc::c_int, wait: bool) -> nix::Result<()> {
        let whole = libc::flock {
            l_type: i16::try_from(kind).unwrap_or(i16::MAX),
            l_whence: i16::try_from(libc::SEEK_SET).unwrap_or(0),
            l_start: 0,
            l_len: 0,
            l_pid: 0,
        };
        let arg = if wait {
            FcntlArg::F_SETLKW(&whole)
        } else {
            FcntlArg::F_SETLK(&whole)
        };

        fcntl(file, arg).map(drop)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        struct Scratch {
            pool: Pool,
            directory: std::path::PathBuf,
        }

        impl std::ops::Deref for Scratch {
            type Target = Pool;

            fn deref(&self) -> &Pool {
                &self.pool
            }
        }

        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.directory);
            }
        }

        fn scratch(name: &str, bytes: usize) -> Scratch {
            let directory = std::env::temp_dir().join(format!(
                "microscope-ring-lease-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&directory);
            let pool = Pool::new(&directory, bytes).expect("a pool");
            Scratch { pool, directory }
        }

        fn pool(name: &str) -> Scratch {
            scratch(name, SLOTS)
        }

        const NONE: Duration = Duration::ZERO;

        #[test]
        fn a_process_holds_no_more_than_its_own_limit() {
            let (limit, _) =
                nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_MEMLOCK)
                    .expect("the limit");
            let limit = usize::try_from(limit).unwrap_or(usize::MAX);
            let half = own_limit(limit / 2).expect("half the limit");
            let rest = own_limit(limit - limit / 2).expect("the other half");
            assert!(own_limit(1).is_none(), "the limit is held");

            drop(rest);
            assert!(
                own_limit(limit - limit / 2 + 1).is_none(),
                "only the other half is free"
            );
            let again = own_limit(limit - limit / 2).expect("the other half again");
            drop((half, again));
            assert!(own_limit(limit).is_some(), "all of it");
        }

        #[test]
        fn leases_never_hold_more_than_the_pool() {
            let pool = pool("fits");
            let most = pool.take(200, Wanted::Try, NONE).expect("200 of 256");
            let rest = pool.take(56, Wanted::Try, NONE).expect("the other 56");
            assert!(
                pool.take(1, Wanted::Try, NONE).is_none(),
                "the pool is full"
            );

            drop(rest);
            assert!(pool.take(57, Wanted::Try, NONE).is_none(), "56 are free");
            let again = pool.take(56, Wanted::Try, NONE).expect("56 again");
            drop((most, again));
            assert!(pool.take(256, Wanted::Try, NONE).is_some(), "all of it");
            assert!(pool.take(257, Wanted::Try, NONE).is_none(), "more than all");
        }

        #[test]
        fn a_lease_waits_for_another_to_let_go_or_gives_up() {
            let pool = pool("waits");
            let held = pool.take(200, Wanted::Try, NONE).expect("200 of 256");
            assert!(
                pool.take(100, Wanted::Wait, Duration::from_millis(60))
                    .is_none(),
                "nothing was let go"
            );

            std::thread::scope(|scope| {
                let files = Arc::clone(&pool.files);
                scope.spawn(move || {
                    let mut waiters = files.waiters.lock().unwrap_or_else(PoisonError::into_inner);
                    while *waiters == 0 {
                        waiters = files
                            .waiter_joined
                            .wait(waiters)
                            .unwrap_or_else(PoisonError::into_inner);
                    }
                    drop(waiters);
                    drop(held);
                });
                let taken = pool.take(100, Wanted::Wait, Duration::from_secs(60));
                assert!(taken.is_some(), "the lease let go of is taken");
            });
        }

        #[test]
        fn a_lease_beside_another_does_not_wait() {
            let pool = pool("beside");
            let held = pool.take(SLOTS, Wanted::Try, NONE).expect("all of it");
            let most = Duration::from_secs(60);
            let started = Instant::now();
            assert!(pool.take(1, Wanted::Beside, most).is_none(), "full");
            assert!(started.elapsed() < most, "it waited");

            drop(held);
            assert!(pool.take(1, Wanted::Beside, most).is_some(), "free");
        }

        const OTHER_POOL: &str = "MICROSCOPE_TEST_LEASE_POOL";

        #[test]
        fn another_process_is_refused_a_lease_until_it_is_let_go() {
            if let Some(directory) = std::env::var_os(OTHER_POOL) {
                let pool = Pool::new(Path::new(&directory), SLOTS).expect("the pool");
                let taken = pool.take(1, Wanted::Try, NONE).is_some();
                println!("taken: {taken}");
                return;
            }

            let pool = pool("processes");
            let directory = pool.directory.clone();
            let other = || {
                let output = std::process::Command::new(
                    std::env::current_exe().expect("test executable"),
                )
                .args([
                    "--exact",
                    "backend::linux::perf::lease::imp::tests::another_process_is_refused_a_lease_until_it_is_let_go",
                    "--nocapture",
                ])
                .env(OTHER_POOL, &directory)
                .output()
                .expect("run the test executable");
                assert!(output.status.success(), "{output:?}");
                String::from_utf8_lossy(&output.stdout).contains("taken: true")
            };

            let held = pool.take(SLOTS, Wanted::Try, NONE).expect("all of it");
            assert!(!other(), "another process took a slot this one holds");
            drop(held);
            assert!(other(), "another process was refused a free slot");
        }

        #[test]
        fn a_lease_let_go_is_free_while_a_child_forked_holding_it_waits() {
            use std::io::Read as _;
            use std::os::fd::AsRawFd as _;

            use crate::backend::linux::sys::{BeforeExec, Gate, before_exec};

            let pool = pool("forked");
            let held = pool.take(SLOTS, Wanted::Try, NONE).expect("all of it");

            let pipe = || nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).expect("a pipe");
            let ((pid_read, pid_write), (go_read, go_write)) = (pipe(), pipe());
            let mut command = std::process::Command::new("true");
            before_exec(
                &mut command,
                BeforeExec {
                    gate: Some(Gate {
                        pid: pid_write.as_raw_fd(),
                        go_read: go_read.as_raw_fd(),
                        go_write: go_write.as_raw_fd(),
                    }),
                    ..BeforeExec::default()
                },
            );

            let (again, status) = std::thread::scope(|scope| {
                let child = scope.spawn(move || command.spawn()?.wait());
                let mut pid = [0_u8; 4];
                std::fs::File::from(pid_read)
                    .read_exact(&mut pid)
                    .expect("the child waits at its gate");

                drop(held);
                let again = pool.take(SLOTS, Wanted::Try, NONE);
                nix::unistd::write(&go_write, &[1]).expect("open the gate");
                (again, child.join().expect("the spawner"))
            });
            drop((pid_write, go_read, go_write));

            assert!(status.expect("the child ran").success());
            assert!(
                again.is_some(),
                "the child forked holding the lease kept it"
            );
        }

        #[test]
        fn a_lease_rounds_up_to_whole_slots() {
            let pool = scratch("round", 1000 * SLOTS);
            let first = pool.take(1001, Wanted::Try, NONE).expect("two slots");
            let rest = pool.take(254_000, Wanted::Try, NONE).expect("254 left");
            assert!(pool.take(1, Wanted::Try, NONE).is_none(), "none left");
            drop((first, rest));
        }
    }
}

pub use imp::{Lease, own, take};
