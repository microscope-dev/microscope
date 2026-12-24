//! Dedicated `rayon` worker pools for debug-info loading, with per-worker CPU
//! time accounting.

#[cfg(not(target_os = "linux"))]
use std::cell::RefCell;
use std::num::NonZeroUsize;
#[cfg(not(target_os = "linux"))]
use std::sync::Arc;
#[cfg(not(target_os = "linux"))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

pub const MAX_DEFAULT_JOBS: usize = 16;
const DEFAULT_JOBS: NonZeroUsize = NonZeroUsize::new(MAX_DEFAULT_JOBS).expect("a positive default");
const TEST_JOBS: NonZeroUsize = NonZeroUsize::new(2).expect("a positive default");

pub const JOBS_VARIABLE: &str = "MICROSCOPE_JOBS";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JobsError {
    #[error("{JOBS_VARIABLE} must be a positive number of workers, not {0:?}")]
    Invalid(String),

    #[error("the loader already runs {running} workers, so it cannot run {requested}")]
    AlreadyStarted { running: usize, requested: usize },

    #[error("cannot start the loader's workers: {0}")]
    Start(String),
}

static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
static POOL_INIT: Mutex<()> = Mutex::new(());

static SMALL: OnceLock<rayon::ThreadPool> = OnceLock::new();
static SMALL_INIT: Mutex<()> = Mutex::new(());

#[cfg(target_os = "linux")]
static CLOCKS: Mutex<Vec<nix::time::ClockId>> = Mutex::new(Vec::new());

#[cfg(not(target_os = "linux"))]
static WORKER_SLOTS: Mutex<Vec<Arc<AtomicU64>>> = Mutex::new(Vec::new());

#[cfg(not(target_os = "linux"))]
static CALLER_SLOTS: Mutex<Vec<Arc<AtomicU64>>> = Mutex::new(Vec::new());

#[cfg(not(target_os = "linux"))]
thread_local! {
    static WORKER_SLOT: RefCell<Option<Arc<AtomicU64>>> = const { RefCell::new(None) };
    static CALLER_SLOT: RefCell<Option<Arc<AtomicU64>>> = const { RefCell::new(None) };
}

#[cfg(not(target_os = "linux"))]
#[derive(Clone, Copy)]
struct InFlight {
    workers: u64,
    callers: u64,
    process: u64,
}

static MEASURED: Mutex<Measured> = Mutex::new(Measured {
    running: 0,
    #[cfg(target_os = "linux")]
    cpu: None,
    #[cfg(not(target_os = "linux"))]
    in_flight: None,
});

struct Measured {
    running: usize,
    #[cfg(target_os = "linux")]
    cpu: Option<Duration>,
    #[cfg(not(target_os = "linux"))]
    in_flight: Option<InFlight>,
}

fn measured() -> std::sync::MutexGuard<'static, Measured> {
    MEASURED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(not(target_os = "linux"))]
fn duration_to_ns(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

#[cfg(not(target_os = "linux"))]
fn thread_cpu_ns() -> u64 {
    nix::time::clock_gettime(nix::time::ClockId::CLOCK_THREAD_CPUTIME_ID)
        .map_or(0, |ts| duration_to_ns(Duration::from(ts)))
}

#[cfg(not(target_os = "linux"))]
fn process_cpu_ns() -> u64 {
    nix::time::clock_gettime(nix::time::ClockId::CLOCK_PROCESS_CPUTIME_ID)
        .map_or(0, |ts| duration_to_ns(Duration::from(ts)))
}

#[cfg(not(target_os = "linux"))]
fn sum_slots(slots: &Mutex<Vec<Arc<AtomicU64>>>) -> u64 {
    slots
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .fold(0_u64, |acc, slot| {
            acc.saturating_add(slot.load(Ordering::Relaxed))
        })
}

#[cfg(not(target_os = "linux"))]
fn update_worker_slot() {
    let now = thread_cpu_ns();
    WORKER_SLOT.with(|cell| {
        if let Some(slot) = cell.borrow().as_ref() {
            slot.store(now, Ordering::Relaxed);
        }
    });
}

#[cfg(not(target_os = "linux"))]
fn update_current_thread_slot() {
    let now = thread_cpu_ns();
    let is_worker = WORKER_SLOT.with(|cell| {
        cell.borrow().as_ref().is_some_and(|slot| {
            slot.store(now, Ordering::Relaxed);
            true
        })
    });
    if is_worker {
        return;
    }
    CALLER_SLOT.with(|cell| {
        let mut guard = cell.borrow_mut();
        if let Some(slot) = guard.as_ref() {
            slot.store(now, Ordering::Relaxed);
        } else {
            let slot = Arc::new(AtomicU64::new(now));
            CALLER_SLOTS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Arc::clone(&slot));
            *guard = Some(slot);
        }
    });
}

struct Running;

impl Running {
    fn start() -> Self {
        #[cfg(not(target_os = "linux"))]
        update_current_thread_slot();
        let mut measured = measured();
        #[cfg(not(target_os = "linux"))]
        if measured.running == 0 {
            measured.in_flight = Some(InFlight {
                workers: sum_slots(&WORKER_SLOTS),
                callers: sum_slots(&CALLER_SLOTS),
                process: process_cpu_ns(),
            });
        }
        measured.running += 1;
        #[cfg(target_os = "linux")]
        {
            measured.cpu = None;
        }
        Self
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut measured = measured();
        debug_assert!(measured.running > 0, "a pool job ends only after it starts");
        measured.running -= 1;
        #[cfg(target_os = "linux")]
        {
            measured.cpu = None;
        }
        #[cfg(not(target_os = "linux"))]
        if measured.running == 0 {
            measured.in_flight = None;
        }
    }
}

#[cfg(not(target_os = "linux"))]
struct FlushPoolOnDrop;

#[cfg(not(target_os = "linux"))]
impl Drop for FlushPoolOnDrop {
    fn drop(&mut self) {
        update_worker_slot();
        if !std::thread::panicking() {
            rayon::broadcast(|_| update_worker_slot());
        }
    }
}

#[cfg(target_os = "linux")]
fn register_worker() {
    let tid = nix::unistd::gettid().as_raw();
    // Linux `MAKE_THREAD_CPUCLOCK(tid, CPUCLOCK_SCHED)`: `(~tid << 3) | 6`.
    let clock = nix::time::ClockId::from_raw((!tid << 3) | 6);
    CLOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(clock);
    measured().cpu = None;
}

#[cfg(not(target_os = "linux"))]
fn register_worker() {
    let slot = Arc::new(AtomicU64::new(thread_cpu_ns()));
    WORKER_SLOT.with(|cell| {
        *cell.borrow_mut() = Some(Arc::clone(&slot));
    });
    WORKER_SLOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(slot);
}

#[cfg(target_os = "linux")]
#[must_use]
pub fn cpu() -> Duration {
    let mut measured = measured();
    if measured.running == 0
        && let Some(cpu) = measured.cpu
    {
        return cpu;
    }

    let cpu = CLOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .filter_map(|&clock| nix::time::clock_gettime(clock).ok())
        .map(Duration::from)
        .sum();
    measured.cpu = (measured.running == 0).then_some(cpu);
    cpu
}

#[cfg(not(target_os = "linux"))]
#[must_use]
pub fn cpu() -> Duration {
    update_current_thread_slot();
    let measured = measured();
    let exact = sum_slots(&WORKER_SLOTS);
    measured.in_flight.map_or_else(
        || Duration::from_nanos(exact),
        |in_flight| {
            let callers_delta = sum_slots(&CALLER_SLOTS).saturating_sub(in_flight.callers);
            let process_delta = process_cpu_ns().saturating_sub(in_flight.process);
            let est = in_flight
                .workers
                .saturating_add(process_delta.saturating_sub(callers_delta));
            Duration::from_nanos(exact.max(est))
        },
    )
}

pub fn resolve(
    option: Option<NonZeroUsize>,
    variable: Option<&str>,
    config: Option<NonZeroUsize>,
    cpus: NonZeroUsize,
    under_test: bool,
) -> Result<NonZeroUsize, JobsError> {
    if let Some(jobs) = option {
        return Ok(jobs);
    }

    if let Some(text) = variable {
        return text
            .trim()
            .parse::<NonZeroUsize>()
            .map_err(|_| JobsError::Invalid(text.to_owned()));
    }

    if let Some(jobs) = config {
        return Ok(jobs);
    }

    let most = if under_test { TEST_JOBS } else { DEFAULT_JOBS };
    Ok(cpus.min(most))
}

fn resolve_here(
    option: Option<NonZeroUsize>,
    config: Option<NonZeroUsize>,
) -> Result<NonZeroUsize, JobsError> {
    let variable = std::env::var(JOBS_VARIABLE).ok();
    let cpus = std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN);
    let under_test = std::env::var_os("NEXTEST_RUN_ID").is_some();
    resolve(option, variable.as_deref(), config, cpus, under_test)
}

/// Returns `available_parallelism()` clamped to at most `max`.
///
/// Used by background services (such as the fleet agent) that want a low
/// default cap while still allowing `MICROSCOPE_JOBS` to override it via
/// [`configure`].
#[must_use]
pub fn capped_default_jobs(max: NonZeroUsize) -> NonZeroUsize {
    std::thread::available_parallelism()
        .unwrap_or(NonZeroUsize::MIN)
        .min(max)
}

fn start(jobs: NonZeroUsize) -> Result<&'static rayon::ThreadPool, JobsError> {
    if let Some(pool) = POOL.get() {
        return Ok(pool);
    }

    let _guard = POOL_INIT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(pool) = POOL.get() {
        return Ok(pool);
    }

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs.get())
        .thread_name(|index| format!("microscope-load-{index}"))
        .start_handler(|_| register_worker())
        .build()
        .map_err(|error| JobsError::Start(error.to_string()))?;

    pool.broadcast(|_| ());

    Ok(POOL.get_or_init(|| pool))
}

pub fn configure(
    option: Option<NonZeroUsize>,
    config: Option<NonZeroUsize>,
) -> Result<usize, JobsError> {
    let requested = resolve_here(option, config)?;
    let running = start(requested)?.current_num_threads();
    if running != requested.get() {
        return Err(JobsError::AlreadyStarted {
            running,
            requested: requested.get(),
        });
    }

    Ok(running)
}

fn run_on_pool<R: Send>(pool: &rayon::ThreadPool, work: impl FnOnce() -> R + Send) -> R {
    #[cfg(target_os = "linux")]
    {
        let _running = Running::start();
        pool.install(work)
    }
    #[cfg(not(target_os = "linux"))]
    {
        pool.install(|| {
            let _running = Running::start();
            let _flush = FlushPoolOnDrop;
            work()
        })
    }
}

/// Runs `work` on the shared loader pool, or inline if already on a `rayon`
/// worker thread to avoid nested pool switches.
#[doc(hidden)]
pub fn install<R: Send>(work: impl FnOnce() -> R + Send) -> Result<R, JobsError> {
    if rayon::current_thread_index().is_some() {
        return Ok(work());
    }

    let pool = match POOL.get() {
        Some(pool) => pool,
        None => start(resolve_here(None, None)?)?,
    };

    Ok(run_on_pool(pool, work))
}

/// Runs small loads on a dedicated single-thread pool so they don't spin up the
/// full worker pool or contend with large parallel loads.
#[doc(hidden)]
pub fn install_small<R: Send>(work: impl FnOnce() -> R + Send) -> Result<R, JobsError> {
    if rayon::current_thread_index().is_some() {
        return Ok(work());
    }

    if let Some(pool) = POOL.get().filter(|pool| pool.current_num_threads() == 1) {
        return Ok(run_on_pool(pool, work));
    }

    let pool = if let Some(pool) = SMALL.get() {
        pool
    } else {
        let _guard = SMALL_INIT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pool) = SMALL.get() {
            pool
        } else {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(1)
                .thread_name(|_| "microscope-load-small".to_owned())
                .start_handler(|_| register_worker())
                .build()
                .map_err(|error| JobsError::Start(error.to_string()))?;
            pool.broadcast(|_| ());
            SMALL.get_or_init(|| pool)
        }
    };

    Ok(run_on_pool(pool, work))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn concurrent_non_pool_cpu_is_not_attributed_to_the_pool() {
        use std::sync::Barrier;

        // Warm the pool once before measuring.
        install(|| ()).expect("the pool");
        let before = cpu();
        let barrier = Barrier::new(2);

        std::thread::scope(|scope| {
            scope.spawn(|| {
                install(|| {
                    barrier.wait();
                    // Park on a condvar/sleep without burning worker CPU while the
                    // outside thread burns 40 ms of CPU time.
                    barrier.wait();
                })
                .expect("the pool");
            });

            barrier.wait();
            let burn_start =
                nix::time::clock_gettime(nix::time::ClockId::CLOCK_THREAD_CPUTIME_ID).unwrap();
            while Duration::from(
                nix::time::clock_gettime(nix::time::ClockId::CLOCK_THREAD_CPUTIME_ID).unwrap(),
            )
            .saturating_sub(Duration::from(burn_start))
                < Duration::from_millis(40)
            {
                std::hint::spin_loop();
            }
            barrier.wait();
        });

        let pool_spent = cpu().saturating_sub(before);
        assert!(
            pool_spent < Duration::from_millis(10),
            "expected idle pool workers to accrue <10ms while non-pool thread burned 40ms, got {pool_spent:?}"
        );
    }

    #[test]
    fn work_still_running_on_the_pool_is_counted() {
        use std::sync::atomic::AtomicBool;

        let before = cpu();
        assert_eq!(cpu(), before);

        let seen = AtomicBool::new(false);
        let grew = std::thread::scope(|scope| {
            scope.spawn(|| {
                install(|| {
                    rayon::broadcast(|_| {
                        while !seen.load(Ordering::Relaxed) {
                            std::hint::spin_loop();
                        }
                    });
                })
                .expect("the pool");
            });

            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let mut grew = Duration::ZERO;
            while grew < Duration::from_millis(20) && std::time::Instant::now() < deadline {
                grew = cpu().saturating_sub(before);
            }
            seen.store(true, Ordering::Relaxed);
            grew
        });
        assert!(grew >= Duration::from_millis(20), "{grew:?}");

        let after = cpu();
        assert!(after >= before + grew, "{after:?} {before:?} {grew:?}");
    }

    #[test]
    fn the_first_source_that_says_wins() {
        let n = |count| NonZeroUsize::new(count);
        let cpus = n(64).unwrap();
        let resolved = |option, variable, config, under_test| {
            resolve(option, variable, config, cpus, under_test).map(NonZeroUsize::get)
        };

        assert_eq!(resolved(n(3), Some("5"), n(7), false), Ok(3));
        assert_eq!(resolved(None, Some(" 5\n"), n(7), false), Ok(5));
        assert_eq!(resolved(None, None, n(7), true), Ok(7));
        assert_eq!(resolved(None, None, None, false), Ok(MAX_DEFAULT_JOBS));
        assert_eq!(resolved(None, None, None, true), Ok(2));
        assert_eq!(
            resolve(None, None, None, NonZeroUsize::MIN, false).map(NonZeroUsize::get),
            Ok(1)
        );
        for invalid in ["0", "-1", "", "many"] {
            assert_eq!(
                resolved(None, Some(invalid), n(7), false),
                Err(JobsError::Invalid(invalid.to_owned()))
            );
        }
    }

    #[test]
    fn nested_install_stays_on_outer_pool_and_accounts_cpu() {
        let burn = |ms: u64| {
            let start =
                nix::time::clock_gettime(nix::time::ClockId::CLOCK_THREAD_CPUTIME_ID).unwrap();
            while Duration::from(
                nix::time::clock_gettime(nix::time::ClockId::CLOCK_THREAD_CPUTIME_ID).unwrap(),
            )
            .saturating_sub(Duration::from(start))
                < Duration::from_millis(ms)
            {
                std::hint::spin_loop();
            }
        };

        // Warm both pools once before measuring.
        install(|| ()).expect("main pool");
        install_small(|| ()).expect("small pool");

        let before = cpu();
        let (outer_name, inner_name, inner_small_name) = install(|| {
            let outer = std::thread::current().name().unwrap_or_default().to_owned();
            let inner = install(|| {
                burn(15);
                std::thread::current().name().unwrap_or_default().to_owned()
            })
            .expect("nested install");
            let inner_small = install_small(|| {
                burn(15);
                std::thread::current().name().unwrap_or_default().to_owned()
            })
            .expect("nested install_small");
            (outer, inner, inner_small)
        })
        .expect("outer install");
        let spent = cpu().saturating_sub(before);

        assert!(
            outer_name.starts_with("microscope-load-"),
            "unexpected outer thread name: {outer_name}"
        );
        assert_eq!(inner_name, outer_name);
        assert_eq!(inner_small_name, outer_name);
        assert!(
            spent >= Duration::from_millis(20),
            "expected nested install CPU to be accounted (>=20ms), got {spent:?}"
        );

        let before_small = cpu();
        let (small_outer, small_inner) = install_small(|| {
            let outer = std::thread::current().name().unwrap_or_default().to_owned();
            let inner = install(|| {
                burn(15);
                std::thread::current().name().unwrap_or_default().to_owned()
            })
            .expect("install inside install_small");
            (outer, inner)
        })
        .expect("outer install_small");
        let small_spent = cpu().saturating_sub(before_small);

        assert!(
            small_outer.starts_with("microscope-load-"),
            "unexpected small thread name: {small_outer}"
        );
        assert_eq!(small_inner, small_outer);
        assert!(
            small_spent >= Duration::from_millis(10),
            "expected install_small nested CPU to be accounted (>=10ms), got {small_spent:?}"
        );
    }

    #[test]
    fn capped_default_jobs_clamps_to_cap() {
        let one = NonZeroUsize::MIN;
        assert_eq!(capped_default_jobs(one), one);
        let two = NonZeroUsize::new(2).unwrap();
        assert!(capped_default_jobs(two) <= two);
        assert!(capped_default_jobs(two) >= one);
    }
}
