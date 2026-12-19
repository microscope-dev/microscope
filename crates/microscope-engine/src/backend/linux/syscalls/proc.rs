//! Zero-privilege, zero-stopping statistical syscall profiler backed by
//! `/proc/<pid>/task/<tid>/syscall` and live memory stack unwinding.
//!
//! Periodically samples every thread of the tracked process(es). Whenever a
//! thread is asleep inside a system call, records a `TraceEvent::Call` whose
//! duration equals the elapsed sampling interval and whose user stack is
//! unwound via `SharedStacks::unwind_live` (`process_vm_readv`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::ptrace::{TraceOptions, monotonic};
use super::{Sink, stacks::SharedStacks};
use crate::backend::linux::proc_status::{Asleep, ThreadFiles};
use crate::model::{Pid, Tid};
use crate::syscalls::{Abi, EventFlags, Outcome, SyscallEvent, SyscallId, TraceEvent};
use crate::unwind::{PROGRAM_COUNTER, STACK_POINTER};

/// Default sampling interval when `--syscalls sampled` is requested without `--snapshots`.
pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(50);

const MOST_KEPT_THREADS: usize = 256;
const STOP_POLL: Duration = Duration::from_millis(10);

struct TrackedProcess {
    files: BTreeMap<u32, ThreadFiles>,
}

impl TrackedProcess {
    const fn new() -> Self {
        Self {
            files: BTreeMap::new(),
        }
    }

    fn refresh_threads(&mut self, pid: u32) -> Option<Vec<u32>> {
        let entries = std::fs::read_dir(format!("/proc/{pid}/task")).ok()?;
        let mut tids: Vec<u32> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().to_str()?.parse::<u32>().ok())
            .collect();
        tids.sort_unstable();

        let kept = tids.get(..MOST_KEPT_THREADS).unwrap_or(&tids);
        self.files
            .retain(|tid, files| kept.binary_search(tid).is_ok() && files.live());
        for &tid in kept {
            if !self.files.contains_key(&tid)
                && let Ok(opened) = ThreadFiles::open(pid, tid)
            {
                self.files.insert(tid, opened);
            }
        }
        Some(tids)
    }

    fn asleep(&self, pid: u32, tid: u32) -> Option<Asleep> {
        if let Some(files) = self.files.get(&tid) {
            return files.asleep().ok().flatten();
        }
        ThreadFiles::open(pid, tid).ok()?.asleep().ok().flatten()
    }
}

/// Samples `/proc/<pid>/task/<tid>/syscall` for `pids` every `interval` until
/// `stop` is set or every tracked process exits.
pub fn sample_running(
    pids: &[u32],
    interval: Duration,
    trace: &TraceOptions,
    stop: &AtomicBool,
    sink: &mut impl Sink,
) -> Result<(), String> {
    let interval = interval.max(Duration::from_millis(5));
    let mut tracked: BTreeMap<u32, TrackedProcess> = pids
        .iter()
        .copied()
        .map(|pid| (pid, TrackedProcess::new()))
        .collect();

    if let Some(&first) = pids.first() {
        sink.attached(first);
    }

    let mut previous = monotonic();
    let default_ns = u64::try_from(interval.as_nanos()).unwrap_or(u64::MAX);

    while !stop.load(Ordering::Relaxed) {
        if !sleep_until_or_stop(interval, stop) {
            break;
        }

        let now = monotonic();
        let elapsed_ns = now.saturating_sub(previous).max(1).min(default_ns * 4);
        previous = now;

        if trace.follow {
            discover_children(&mut tracked);
        }

        let live_pids: Vec<u32> = tracked.keys().copied().collect();
        let mut exited_pids = Vec::new();
        let mut sampled_calls: u64 = 0;

        for pid in live_pids {
            let Some(process) = tracked.get_mut(&pid) else {
                continue;
            };
            let Some(tids) = process.refresh_threads(pid) else {
                exited_pids.push(pid);
                continue;
            };

            let model_pid = Pid::new(pid);
            for tid in tids {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let Some(asleep) = process.asleep(pid, tid) else {
                    continue;
                };
                let call = SyscallId::new(Abi::X86_64, asleep.number);
                if !trace.calls.contains(call) {
                    continue;
                }

                let stack = unwind_asleep(trace.stacks.as_ref(), model_pid, tid, &asleep);
                let entered = now.saturating_sub(elapsed_ns);
                sink.event(TraceEvent::Call(SyscallEvent {
                    thread: Tid::new(tid),
                    process: model_pid,
                    call,
                    args: asleep.args,
                    captured: Vec::new(),
                    outcome: Outcome::Returned(0),
                    entered: Some(entered),
                    exited: Some(now),
                    stack,
                    flags: EventFlags::default(),
                }));
                sampled_calls += 1;
            }
        }

        for pid in exited_pids {
            tracked.remove(&pid);
        }

        sink.cost(sampled_calls, 0);
        sink.tick(now);

        if tracked.is_empty() {
            break;
        }
    }

    Ok(())
}

fn unwind_asleep(
    stacks: Option<&SharedStacks>,
    process: Pid,
    tid: u32,
    asleep: &Asleep,
) -> Option<crate::syscalls::CallStack> {
    let stacks = stacks?;
    let mut guard = stacks.lock().ok()?;
    let registers = [
        (PROGRAM_COUNTER, asleep.instruction),
        (STACK_POINTER, asleep.stack_pointer),
    ];
    Some(guard.unwind_live(process, u64::from(tid), &registers, None))
}

fn discover_children(tracked: &mut BTreeMap<u32, TrackedProcess>) {
    let parents: Vec<u32> = tracked.keys().copied().collect();
    for pid in parents {
        let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let Ok(text) = std::fs::read_to_string(entry.path().join("children")) else {
                continue;
            };
            for token in text.split_ascii_whitespace() {
                if let Ok(child) = token.parse::<u32>() {
                    tracked.entry(child).or_insert_with(TrackedProcess::new);
                }
            }
        }
    }
}

fn sleep_until_or_stop(duration: Duration, stop: &AtomicBool) -> bool {
    let deadline = std::time::Instant::now() + duration;
    loop {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return true;
        }
        std::thread::sleep((deadline - now).min(STOP_POLL));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::syscalls::CallSet;

    struct Collect {
        attached: Option<u32>,
        events: Vec<TraceEvent>,
        ticks: usize,
        stop_after_ticks: usize,
        stop_on_event: bool,
        stop: Arc<AtomicBool>,
    }

    impl Sink for Collect {
        fn event(&mut self, event: TraceEvent) {
            self.events.push(event);
            if self.stop_on_event {
                self.stop.store(true, Ordering::Relaxed);
            }
        }

        fn attached(&mut self, process: u32) {
            self.attached = Some(process);
        }

        fn tick(&mut self, _time: u64) {
            self.ticks += 1;
            if self.ticks >= self.stop_after_ticks {
                self.stop.store(true, Ordering::Relaxed);
            }
        }
    }

    #[test]
    fn samples_blocking_syscall_on_sleeping_child_without_stopping() {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();

        let stop = Arc::new(AtomicBool::new(false));
        let trace = TraceOptions {
            calls: CallSet::all(),
            limits: crate::syscalls::captures::Limits::default(),
            verbose: false,
            follow: false,
            stacks: Some(SharedStacks::default()),
            kept_per_second: None,
        };

        let mut sink = Collect {
            attached: None,
            events: Vec::new(),
            ticks: 0,
            stop_after_ticks: 40,
            stop_on_event: true,
            stop: Arc::clone(&stop),
        };
        let result = sample_running(&[pid], Duration::from_millis(15), &trace, &stop, &mut sink);

        let _ = child.kill();
        let _ = child.wait();

        assert!(result.is_ok(), "{result:?}");
        assert_eq!(sink.attached, Some(pid));
        assert!(
            !sink.events.is_empty(),
            "expected at least one sampled blocking syscall"
        );
        for event in &sink.events {
            let TraceEvent::Call(call) = event else {
                panic!("expected Call event, got {event:?}");
            };
            assert_eq!(call.process.get(), pid);
            assert!(call.duration().is_some_and(|d| d > 0));
            assert!(call.stack.is_some());
        }
    }

    #[test]
    fn filter_excludes_unmatched_syscalls_before_emitting() {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();

        // Only trace `getpid`, which `sleep` is not blocked in.
        let mut only_getpid = CallSet::none();
        if let Some(id) = SyscallId::named(Abi::X86_64, "getpid") {
            only_getpid.insert(id);
        }

        let stop = Arc::new(AtomicBool::new(false));
        let trace = TraceOptions {
            calls: only_getpid,
            limits: crate::syscalls::captures::Limits::default(),
            verbose: false,
            follow: false,
            stacks: None,
            kept_per_second: None,
        };

        let mut sink = Collect {
            attached: None,
            events: Vec::new(),
            ticks: 0,
            stop_after_ticks: 5,
            stop_on_event: false,
            stop: Arc::clone(&stop),
        };
        let result = sample_running(&[pid], Duration::from_millis(15), &trace, &stop, &mut sink);

        let _ = child.kill();
        let _ = child.wait();

        assert!(result.is_ok(), "{result:?}");
        assert!(sink.ticks >= 5);
        assert!(
            sink.events.is_empty(),
            "unmatched syscalls must be filtered out, got {:?}",
            sink.events
        );
    }
}
