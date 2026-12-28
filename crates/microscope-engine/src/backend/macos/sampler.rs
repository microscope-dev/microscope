//! Native macOS Mach `task_suspend2` / `task_resume2` suspend-and-copy
//! profiler (`SamplerSession`), emitting structured OS-neutral [`SampleEvent`]
//! batches directly into [`Blocks`] so 100% of `profiler/record::Processor` is
//! reused without fake Linux perf binary packet encoding.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::fd::{AsFd as _, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::model::{Pid, Tid};
use crate::process_atlas::interpreted_walk;
use crate::process_atlas::sampler_wire::{RawGoLayout, RawPyLayout, RawV8Layout, decode_v8};
use crate::target::perf_decode::AARCH64_DWARF_REGISTERS;
use crate::target::perf_types::{Blocks, Counts};
use crate::target::sample_event::{OwnedSample, SampleBlock, SampleEvent};

use super::ProcessAccessTable;
use super::dyld::{DyldHeaderKey, read_dyld_header_key, read_dyld_snapshot};
use super::posix;
use super::stopped_memory::StoppedMemory;
use super::sys::{self, ReceiveRight, SendOnceRight, SendRight};
use super::task::MacosTask;
use super::tid_map::DarwinTidMap;
use super::types::{VM_PROT_EXECUTE, VmRegionInfo};
use super::wire::{DecodedMessage, PreloadHandoff, decode_message, encode_preload_go_ahead};

/// Darwin `TH_STATE_RUNNING` from `<mach/thread_info.h>`.
const TH_STATE_RUNNING: i32 = 1;

/// Synthetic event identifier stamped into emitted `perf` records.
pub const CLOCK_EVENT_ID: u64 = 1;

/// Synthetic event identifier stamped into emitted userspace interpreted stack
/// `Record::Output` records (`Python`, and later `V8`/`Go`).
pub const INTERPRETED_EVENT_ID: u64 = 2;

/// Per-process runtime stack-walking layouts registered via [`Walker`].
#[derive(Debug, Default, Clone)]
pub struct ProcessWalkerState {
    pub python: Option<RawPyLayout>,
    pub v8: Option<RawV8Layout>,
    pub go: Option<RawGoLayout>,
}

/// Configuration for a macOS [`SamplerSession`].
#[derive(Debug, Clone, Copy)]
pub struct SamplerConfig {
    pub period: Duration,
    pub stack_bytes: usize,
    pub switches: bool,
    pub follow_children: bool,
}

#[derive(Debug, Default)]
struct ThreadState {
    capture_tid: u32,
    prev_cpu_us: u64,
    was_running: bool,
    stack_end: u64,
    py_state: u64,
    name_emitted: bool,
}

struct SampledProcess {
    pid: u32,
    task: Arc<MacosTask>,
    dyld_key: Option<DyldHeaderKey>,
    dyld_ticks: u32,
    emitted_images: BTreeSet<(u64, Vec<u8>)>,
    emitted_image_ranges: Vec<(u64, u64)>,
    emitted_anon_exec: BTreeSet<(u64, u64)>,
    threads: BTreeMap<u64, ThreadState>,
    comm_emitted: bool,
    memory: RefCell<StoppedMemory>,
}

/// Reusable per-thread capture scratch inside the brief `task_suspend2` window.
struct ScratchThread {
    port_idx: usize,
    darwin_tid: u64,
    tsd_base: u64,
    captured: bool,

    /// Whether the thread was `TH_STATE_RUNNING` before the task was suspended.
    running: bool,
    cpu_us: u64,
    regs: [u64; AARCH64_DWARF_REGISTERS.len()],
    sp: u64,
    stack_len: usize,
    stack: Vec<u8>,
    discovered_stack_end: Option<u64>,
    interpreted_record: Vec<u8>,
    resolved_py_state: u64,
}

/// Shared state between `perf::Events` (consumer) and the sampler thread (producer).
pub struct SamplerShared {
    queue: Mutex<Blocks>,
    wake_read: OwnedFd,
    wake_write: OwnedFd,
    hold_mask: AtomicU32,
    running: AtomicBool,
    stop: AtomicBool,
    counted: AtomicU64,
    lost_samples: AtomicU64,
    reader_cpu_ns: AtomicU64,
    max_queue_bytes: AtomicU64,
    suspend_ns_samples: Mutex<Vec<u64>>,
    access_table: ProcessAccessTable,
    tid_map: Arc<DarwinTidMap>,
    pending_tasks: Mutex<Vec<(u32, u32, Arc<MacosTask>)>>,
    has_interpreted: AtomicBool,
    interpreted: Mutex<BTreeMap<u32, ProcessWalkerState>>,
}

impl std::fmt::Debug for SamplerShared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SamplerShared")
            .field("running", &self.running.load(Ordering::Relaxed))
            .field("counted", &self.counted.load(Ordering::Relaxed))
            .field("lost_samples", &self.lost_samples.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl SamplerShared {
    pub fn new(access_table: ProcessAccessTable) -> std::io::Result<Arc<Self>> {
        let (wake_read, wake_write) = posix::create_pipe()?;
        let tid_map = access_table.tid_map();
        Ok(Arc::new(Self {
            queue: Mutex::new(Blocks::default()),
            wake_read,
            wake_write,
            hold_mask: AtomicU32::new(0),
            running: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            counted: AtomicU64::new(0),
            lost_samples: AtomicU64::new(0),
            reader_cpu_ns: AtomicU64::new(0),
            max_queue_bytes: AtomicU64::new(64 * 1024 * 1024),
            suspend_ns_samples: Mutex::new(Vec::new()),
            access_table,
            tid_map,
            pending_tasks: Mutex::new(Vec::new()),
            has_interpreted: AtomicBool::new(false),
            interpreted: Mutex::new(BTreeMap::new()),
        }))
    }

    #[must_use]
    pub fn access_table(&self) -> ProcessAccessTable {
        self.access_table.clone()
    }

    pub fn set_py_layout(&self, pid: u32, layout: RawPyLayout) {
        if let Ok(mut map) = self.interpreted.lock() {
            map.entry(pid).or_default().python = Some(layout);
            self.has_interpreted.store(true, Ordering::Release);
        }
    }

    pub fn set_v8_layout(&self, pid: u32, layout: RawV8Layout) {
        if let Ok(mut map) = self.interpreted.lock() {
            map.entry(pid).or_default().v8 = Some(layout);
            self.has_interpreted.store(true, Ordering::Release);
        }
    }

    pub fn set_go_layout(&self, pid: u32, layout: RawGoLayout) {
        if let Ok(mut map) = self.interpreted.lock() {
            map.entry(pid).or_default().go = Some(layout);
            self.has_interpreted.store(true, Ordering::Release);
        }
    }

    pub fn forget_walker(&self, pid: u32) {
        if let Ok(mut map) = self.interpreted.lock() {
            map.remove(&pid);
            self.has_interpreted
                .store(!map.is_empty(), Ordering::Release);
        }
    }

    fn py_layout_for(&self, pid: u32) -> Option<RawPyLayout> {
        if !self.has_interpreted.load(Ordering::Acquire) {
            return None;
        }
        self.interpreted
            .lock()
            .ok()
            .and_then(|map| map.get(&pid).and_then(|s| s.python))
    }

    fn v8_layout_for(&self, pid: u32) -> Option<RawV8Layout> {
        if !self.has_interpreted.load(Ordering::Acquire) {
            return None;
        }
        self.interpreted
            .lock()
            .ok()
            .and_then(|map| map.get(&pid).and_then(|s| s.v8))
    }

    fn go_layout_for(&self, pid: u32) -> Option<RawGoLayout> {
        if !self.has_interpreted.load(Ordering::Acquire) {
            return None;
        }
        self.interpreted
            .lock()
            .ok()
            .and_then(|map| map.get(&pid).and_then(|s| s.go))
    }

    pub fn set_running(&self, on: bool) {
        self.running.store(on, Ordering::Release);
    }

    pub fn set_hold_bit(&self, bit: u32, held: bool) {
        if held {
            self.hold_mask.fetch_or(bit, Ordering::AcqRel);
        } else {
            self.hold_mask.fetch_and(!bit, Ordering::AcqRel);
        }
    }

    pub fn is_paused(&self) -> bool {
        !self.running.load(Ordering::Acquire) || self.hold_mask.load(Ordering::Acquire) != 0
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        posix::signal_pipe(self.wake_write.as_fd());
    }

    #[cfg(test)]
    #[must_use]
    pub fn suspend_p99_ns(&self) -> u64 {
        let Ok(mut samples) = self.suspend_ns_samples.lock() else {
            return 0;
        };
        if samples.is_empty() {
            return 0;
        }
        samples.sort_unstable();
        let idx = ((samples.len() - 1) * 99) / 100;
        samples[idx]
    }

    pub fn set_max_queue_bytes(&self, limit: usize) {
        self.max_queue_bytes
            .store(limit.max(64 * 1024) as u64, Ordering::Release);
    }

    pub fn push_block(&self, block: Vec<SampleEvent>) {
        if block.is_empty() {
            return;
        }
        let block = SampleBlock::Events(block);
        let max_bytes = usize::try_from(self.max_queue_bytes.load(Ordering::Acquire))
            .unwrap_or(64 * 1024 * 1024);
        if let Ok(mut q) = self.queue.lock() {
            let queued: usize = q.filled.iter().map(SampleBlock::approx_bytes).sum();
            if queued.saturating_add(block.approx_bytes()) <= max_bytes {
                q.filled.push(block);
                posix::signal_pipe(self.wake_write.as_fd());
            } else {
                self.lost_samples.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn take_empty_buf(&self) -> Vec<SampleEvent> {
        let Ok(mut q) = self.queue.lock() else {
            return Vec::with_capacity(256);
        };
        while let Some(block) = q.emptied.pop() {
            if let SampleBlock::Events(mut events) = block {
                events.clear();
                return events;
            }
        }
        Vec::with_capacity(256)
    }

    pub fn drain_blocks(&self, out: &mut Blocks) -> usize {
        posix::drain_pipe(self.wake_read.as_fd());
        let Ok(mut q) = self.queue.lock() else {
            return 0;
        };
        let mut bytes = 0_usize;
        for block in q.filled.drain(..) {
            bytes = bytes.saturating_add(block.approx_bytes());
            out.filled.push(block);
        }
        q.emptied.append(&mut out.emptied);
        bytes
    }

    pub fn wait(&self, timeout: Duration, exit: BorrowedFd<'_>) {
        let _ = posix::poll_two_readable(self.wake_read.as_fd(), exit, timeout);
    }

    #[must_use]
    pub fn counts(&self) -> Counts {
        Counts {
            counted: self.counted.load(Ordering::Relaxed),
            lost_samples: self.lost_samples.load(Ordering::Relaxed),
            lost_records: 0,
            untrusted: 0,
            shortened: 0,
            ..Counts::default()
        }
    }

    #[must_use]
    pub fn reader_cpu(&self) -> Duration {
        Duration::from_nanos(self.reader_cpu_ns.load(Ordering::Relaxed))
    }

    /// Returns recorded `task_suspend2`..`task_resume2` durations (nanoseconds)
    /// for p99 overhead verification.
    #[cfg(test)]
    #[must_use]
    pub fn suspend_durations_ns(&self) -> Vec<u64> {
        self.suspend_ns_samples
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }
}

/// Active macOS sampling thread handle.
pub struct SamplerSession {
    shared: Arc<SamplerShared>,
    thread: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for SamplerSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SamplerSession")
            .field("active", &self.thread.is_some())
            .finish_non_exhaustive()
    }
}

impl SamplerSession {
    pub fn spawn(
        shared: Arc<SamplerShared>,
        initial_tasks: Vec<Arc<MacosTask>>,
        handoff_port: Option<Arc<ReceiveRight>>,
        config: SamplerConfig,
    ) -> std::io::Result<Self> {
        for task in &initial_tasks {
            shared.access_table.register_task(task);
        }
        let shared_bg = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name("microscope-macos-sampler".into())
            .spawn(move || {
                run_sampler(&shared_bg, initial_tasks, handoff_port.as_ref(), config);
            })?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    pub fn stop_and_join(&mut self) {
        self.shared.stop();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SamplerSession {
    fn drop(&mut self) {
        self.stop_and_join();
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "single-thread sampling loop coordinating preallocated buffers, dyld sync, and suspend-and-copy"
)]
fn run_sampler(
    shared: &Arc<SamplerShared>,
    initial_tasks: Vec<Arc<MacosTask>>,
    handoff_port: Option<&Arc<ReceiveRight>>,
    config: SamplerConfig,
) {
    let cpu_start = sys::thread_cpu();
    let mut processes: BTreeMap<u32, SampledProcess> = BTreeMap::new();
    let mut scratch: Vec<ScratchThread> = Vec::with_capacity(64);
    let mut handoff_buf = [0_u8; 256];
    let root_pids: Vec<u32> = initial_tasks.iter().map(|t| t.pid()).collect();
    let mut denied_descendants: BTreeSet<u32> = BTreeSet::new();
    let mut last_descendant_scan = Instant::now();

    for task in initial_tasks {
        let pid = task.pid();
        processes.insert(
            pid,
            SampledProcess {
                pid,
                task,
                dyld_key: None,
                dyld_ticks: 0,
                emitted_images: BTreeSet::new(),
                emitted_image_ranges: Vec::new(),
                emitted_anon_exec: BTreeSet::new(),
                threads: BTreeMap::new(),
                comm_emitted: false,
                memory: RefCell::default(),
            },
        );
    }

    // Emit initial COMM + MMAP2 records before sampling ticks begin.
    let mut out = shared.take_empty_buf();
    let now_ns = sys::monotonic_ns();
    for proc in processes.values_mut() {
        emit_comm_and_mmaps(proc, &mut out, now_ns, true);
    }
    if !out.is_empty() {
        shared.push_block(out);
    }

    let period = config.period.max(Duration::from_micros(100));
    let mut next_tick = Instant::now();
    let mut last_tick_ns = sys::monotonic_ns();
    let mut ticks_since_cpu_update = 0_u32;

    while !shared.stop.load(Ordering::Acquire) {
        // 1. Drain any newly spawned children from preload handoff_port, or
        //    poll descendants via `task_for_pid` when attached without preload.
        if let Some(hport) = handoff_port {
            drain_child_handoffs(
                hport,
                &mut handoff_buf,
                config.follow_children,
                shared,
                &mut processes,
            );
        } else if config.follow_children
            && last_descendant_scan.elapsed() >= Duration::from_millis(50)
        {
            last_descendant_scan = Instant::now();
            adopt_attached_descendants(&root_pids, &mut denied_descendants, shared, &mut processes);
        }
        // Drain dynamically registered tasks.
        if let Ok(mut pending) = shared.pending_tasks.lock() {
            for (pid, ppid, task) in pending.drain(..) {
                processes.entry(pid).or_insert_with(|| {
                    let mut out = shared.take_empty_buf();
                    let t = sys::monotonic_ns();
                    out.push(SampleEvent::Fork {
                        pid: Pid::new(pid),
                        ppid: Pid::new(ppid),
                        tid: Tid::new(pid),
                        ptid: Tid::new(ppid),
                        time: t,
                    });
                    let mut proc = SampledProcess {
                        pid,
                        task,
                        dyld_key: None,
                        dyld_ticks: 0,
                        emitted_images: BTreeSet::new(),
                        emitted_image_ranges: Vec::new(),
                        emitted_anon_exec: BTreeSet::new(),
                        threads: BTreeMap::new(),
                        comm_emitted: false,
                        memory: RefCell::default(),
                    };
                    emit_comm_and_mmaps(&mut proc, &mut out, t, true);
                    shared.push_block(out);
                    proc
                });
            }
        }

        let now_inst = Instant::now();
        if now_inst < next_tick {
            let sleep_dur = (next_tick - now_inst).min(Duration::from_millis(5));
            thread::sleep(sleep_dur);
            continue;
        }
        next_tick += period;
        let now_after = Instant::now();
        if next_tick < now_after {
            let missed =
                u64::try_from((now_after - next_tick).as_nanos() / period.as_nanos().max(1))
                    .unwrap_or(0);
            if missed > 0 && !shared.is_paused() {
                shared.lost_samples.fetch_add(missed, Ordering::Relaxed);
                let mut lost_out = shared.take_empty_buf();
                lost_out.push(SampleEvent::Lost {
                    count: missed,
                    time: sys::monotonic_ns(),
                });
                shared.push_block(lost_out);
            }
            next_tick = now_after + period;
        }

        if shared.is_paused() {
            last_tick_ns = sys::monotonic_ns();
            continue;
        }

        let tick_ns = sys::monotonic_ns();
        let wall_dt_ns = tick_ns.saturating_sub(last_tick_ns).max(1);
        last_tick_ns = tick_ns;

        let mut out = shared.take_empty_buf();
        let mut dead_pids = Vec::new();
        for (&pid, proc) in &mut processes {
            if sys::process_exited(pid) {
                dead_pids.push(pid);
                continue;
            }
            sample_process(
                proc,
                shared,
                &config,
                tick_ns,
                wall_dt_ns,
                &mut scratch,
                &mut out,
            );
        }
        for pid in dead_pids {
            if let Some(proc) = processes.remove(&pid) {
                for ts in proc.threads.values() {
                    out.push(SampleEvent::Exit {
                        pid: Pid::new(pid),
                        tid: Tid::new(ts.capture_tid),
                        time: tick_ns,
                    });
                }
                out.push(SampleEvent::Exit {
                    pid: Pid::new(pid),
                    tid: Tid::new(pid),
                    time: tick_ns,
                });
            }
        }
        if !out.is_empty() {
            shared.push_block(out);
        }

        ticks_since_cpu_update = ticks_since_cpu_update.wrapping_add(1);
        if ticks_since_cpu_update.is_multiple_of(32) {
            let cpu = sys::thread_cpu().saturating_sub(cpu_start);
            shared.reader_cpu_ns.store(
                u64::try_from(cpu.as_nanos()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        }
    }

    let cpu = sys::thread_cpu().saturating_sub(cpu_start);
    shared.reader_cpu_ns.store(
        u64::try_from(cpu.as_nanos()).unwrap_or(u64::MAX),
        Ordering::Relaxed,
    );
}

fn drain_child_handoffs(
    hport: &ReceiveRight,
    buf: &mut [u8],
    follow_children: bool,
    shared: &Arc<SamplerShared>,
    processes: &mut BTreeMap<u32, SampledProcess>,
) {
    for _ in 0..16 {
        let Ok(n) = sys::mach_msg_recv(hport, buf, Some(0)) else {
            break;
        };
        let slice = buf.get(..n).unwrap_or_default();
        let Ok(DecodedMessage::PreloadHandoff(PreloadHandoff {
            reply_port,
            task_port,
            pid,
            ppid,
            ..
        })) = decode_message(slice)
        else {
            continue;
        };
        let reply = SendOnceRight::from_raw(reply_port);
        let Some(tp) = SendRight::from_raw(task_port) else {
            release_reply(reply);
            continue;
        };
        // Same-PID handoff: target called `execve(2)` and XNU replaced its Mach task!
        // Swap the task port in place and emit updated comm + dyld mmaps without `RECORD_FORK`.
        if let Some(existing) = processes.get_mut(&pid) {
            let _ = existing.task.swap_exec_handoff(tp, reply);
            existing.dyld_key = None;
            existing.dyld_ticks = 0;
            existing.emitted_images.clear();
            existing.emitted_image_ranges.clear();
            existing.emitted_anon_exec.clear();
            existing.comm_emitted = false;
            let mut out = shared.take_empty_buf();
            let t = sys::monotonic_ns();
            emit_comm_and_mmaps(existing, &mut out, t, true);
            shared.push_block(out);
            let _ = existing.task.release_preload();
            continue;
        }
        if !follow_children {
            release_reply(reply);
            continue;
        }
        let task = Arc::new(MacosTask::from_handoff(pid, tp, reply, None));
        shared.access_table.register_task(&task);
        let mut out = shared.take_empty_buf();
        let t = sys::monotonic_ns();
        out.push(SampleEvent::Fork {
            pid: Pid::new(pid),
            ppid: Pid::new(ppid),
            tid: Tid::new(pid),
            ptid: Tid::new(ppid),
            time: t,
        });
        let mut proc = SampledProcess {
            pid,
            task: Arc::clone(&task),
            dyld_key: None,
            dyld_ticks: 0,
            emitted_images: BTreeSet::new(),
            emitted_image_ranges: Vec::new(),
            emitted_anon_exec: BTreeSet::new(),
            threads: BTreeMap::new(),
            comm_emitted: false,
            memory: RefCell::default(),
        };
        emit_comm_and_mmaps(&mut proc, &mut out, t, true);
        shared.push_block(out);
        processes.insert(pid, proc);
        // Release the spawned child immediately so it runs at full native speed.
        let _ = task.release_preload();
    }
}

fn release_reply(reply_port: Option<SendOnceRight>) {
    if let Some(reply) = reply_port {
        let msg = encode_preload_go_ahead(reply.as_raw());
        if sys::mach_msg_send(&msg).is_ok() {
            let _ = reply.into_raw();
        }
    }
}

/// Discovers and attaches to descendants spawned while profiling an attached
/// process (`record -p`) where `libmicroscope_preload.dylib` is not loaded.
fn adopt_attached_descendants(
    root_pids: &[u32],
    denied: &mut BTreeSet<u32>,
    shared: &Arc<SamplerShared>,
    processes: &mut BTreeMap<u32, SampledProcess>,
) {
    let mut skip: BTreeSet<u32> = processes.keys().copied().collect();
    skip.extend(denied.iter().copied());
    for &root in root_pids {
        if !processes.contains_key(&root) {
            continue;
        }
        for kid in super::perf::descendants_except(root, &skip) {
            skip.insert(kid);
            let Ok(raw_task) = MacosTask::attach_pid(kid) else {
                denied.insert(kid);
                continue;
            };
            let task = Arc::new(raw_task);
            shared.access_table.register_task(&task);
            let ppid = sys::proc_bsd_summary(kid).map_or(root, |s| s.ppid);
            let mut out = shared.take_empty_buf();
            let t = sys::monotonic_ns();
            out.push(SampleEvent::Fork {
                pid: Pid::new(kid),
                ppid: Pid::new(ppid),
                tid: Tid::new(kid),
                ptid: Tid::new(ppid),
                time: t,
            });
            let mut proc = SampledProcess {
                pid: kid,
                task,
                dyld_key: None,
                dyld_ticks: 0,
                emitted_images: BTreeSet::new(),
                emitted_image_ranges: Vec::new(),
                emitted_anon_exec: BTreeSet::new(),
                threads: BTreeMap::new(),
                comm_emitted: false,
                memory: RefCell::default(),
            };
            emit_comm_and_mmaps(&mut proc, &mut out, t, true);
            shared.push_block(out);
            processes.insert(kid, proc);
        }
    }
}

fn emit_comm_and_mmaps(
    proc: &mut SampledProcess,
    out: &mut Vec<SampleEvent>,
    time_ns: u64,
    scan_anon: bool,
) {
    if !proc.comm_emitted {
        let name = sys::proc_bsd_summary(proc.pid)
            .map(|s| s.name)
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!("pid-{}", proc.pid));
        out.push(SampleEvent::Comm {
            pid: Pid::new(proc.pid),
            tid: Tid::new(proc.pid),
            name: name.into_bytes(),
            exec: true,
            time: time_ns,
        });
        proc.comm_emitted = true;
    }

    let mut dyld_changed = false;
    if let Ok(key) = read_dyld_header_key(&proc.task)
        && (key.is_none() || key != proc.dyld_key)
        && let Ok(snap) = read_dyld_snapshot(&proc.task, false)
    {
        proc.dyld_key = key;
        dyld_changed = true;
        for img in snap.images {
            let path_bytes = img.path.as_os_str().as_bytes().to_vec();
            let map_key = (img.load_address, path_bytes.clone());
            if !proc.emitted_images.insert(map_key) {
                continue;
            }
            let inode = fs::metadata(&img.path).map_or(0, |m| m.ino());
            let len = macho_image_span(&img.path).unwrap_or(0x10_0000);
            proc.emitted_image_ranges
                .push((img.load_address, img.load_address.saturating_add(len)));
            out.push(SampleEvent::Mmap {
                pid: Pid::new(proc.pid),
                start: img.load_address,
                length: len,
                file_offset: 0,
                inode: Some(inode),
                executable: true,
                path: path_bytes,
                time: time_ns,
            });
        }
    }

    // Emit anonymous executable VM regions (e.g., V8 / JSC / WASM `MAP_JIT`
    // ranges) that do not overlap any loaded Mach-O image so `Processor::mmap`
    // classifies generated JIT code identically to Linux `perf` `//anon` maps.
    // Walking the full Mach VM map acquires the kernel VM lock and takes ~1 ms
    // per call, so only scan on initial attach, when dyld images change, or at
    // a low cadence. `emit_code_just_seen` covers what is sampled in between.
    if (scan_anon || dyld_changed)
        && let Ok(regions) = proc.task.vm_regions()
    {
        for region in regions {
            emit_generated_code(proc, &region, out, time_ns);
        }
    }
}

/// Emits an executable region that belongs to no image, once.
fn emit_generated_code(
    proc: &mut SampledProcess,
    region: &VmRegionInfo,
    out: &mut Vec<SampleEvent>,
    time_ns: u64,
) {
    let end = region.address.saturating_add(region.size);
    if region.size == 0
        || (region.protection & VM_PROT_EXECUTE) == 0
        || proc
            .emitted_image_ranges
            .iter()
            .any(|&(s, e)| region.address < e && s < end)
        || !proc.emitted_anon_exec.insert((region.address, region.size))
    {
        return;
    }
    out.push(SampleEvent::Mmap {
        pid: Pid::new(proc.pid),
        start: region.address,
        length: region.size,
        file_offset: 0,
        inode: Some(0),
        executable: true,
        path: b"//anon".to_vec(),
        time: time_ns,
    });
}

/// Emits the mappings that this tick's samples ran in and that no scan has seen yet, such
/// as code just compiled. Without them those frames would have no owner and no name.
fn emit_code_just_seen(
    proc: &mut SampledProcess,
    threads: &[ScratchThread],
    out: &mut Vec<SampleEvent>,
    time_ns: u64,
) {
    let known = |proc: &SampledProcess, address: u64| {
        let holds = |start: u64, end: u64| start <= address && address < end;
        proc.emitted_image_ranges.iter().any(|&(s, e)| holds(s, e))
            || proc
                .emitted_anon_exec
                .iter()
                .any(|&(start, size)| holds(start, start.saturating_add(size)))
    };

    let mut unknown = BTreeSet::new();
    for thread in threads {
        let idle = proc
            .threads
            .get(&thread.darwin_tid)
            .is_some_and(|before| before.prev_cpu_us == thread.cpu_us);
        if !thread.captured || idle {
            continue;
        }
        let javascript = decode_v8(&thread.interpreted_record).ok();
        let frames = javascript.iter().flat_map(|stack| stack.frames);
        unknown.extend(
            thread
                .regs
                .get(32)
                .copied()
                .into_iter()
                .chain(frames.map(|frame| frame.pc))
                .filter(|&address| !known(proc, address)),
        );
    }
    if unknown.is_empty() {
        return;
    }

    // A library loaded since the last look is not generated code.
    emit_comm_and_mmaps(proc, out, time_ns, false);
    for address in unknown {
        if !known(proc, address)
            && let Some(region) = proc.task.vm_region_at(address)
        {
            emit_generated_code(proc, &region, out, time_ns);
        }
    }
}

pub(super) fn macho_image_span(path: &std::path::Path) -> Option<u64> {
    use object::{Object as _, ObjectSegment as _};

    if let Some(cache) = super::debug_modules::system_shared_cache()
        && let Some((_, size)) = path.to_str().and_then(|path| cache.image_text_range(path))
    {
        return Some(size);
    }
    if let Ok(file) = fs::File::open(path) {
        let cache = object::ReadCache::new(file);
        if let Ok(obj) = crate::debug_info::macho::parse_native_read_ref(&cache) {
            for seg in obj.segments() {
                if seg.name().ok().flatten() == Some("__TEXT") && seg.size() > 0 {
                    return Some(seg.size());
                }
            }
            let mut min_addr = u64::MAX;
            let mut max_end = 0_u64;
            for seg in obj.segments() {
                if seg.name().ok().flatten() == Some("__PAGEZERO") {
                    continue;
                }
                let s = seg.address();
                let e = s.saturating_add(seg.size());
                if e > s {
                    min_addr = min_addr.min(s);
                    max_end = max_end.max(e);
                }
            }
            if max_end > min_addr {
                return Some(max_end.saturating_sub(min_addr));
            }
        }
    }
    None
}

#[expect(
    clippy::too_many_lines,
    reason = "suspend-and-copy hot path with strict minimal work inside task_suspend2..task_resume2"
)]
fn sample_process(
    proc: &mut SampledProcess,
    shared: &Arc<SamplerShared>,
    config: &SamplerConfig,
    tick_ns: u64,
    wall_dt_ns: u64,
    scratch: &mut Vec<ScratchThread>,
    out: &mut Vec<SampleEvent>,
) {
    let py_layout = shared.py_layout_for(proc.pid);
    let v8_layout = shared.v8_layout_for(proc.pid);
    let go_layout = shared.go_layout_for(proc.pid);

    // Refresh dyld mappings on first tick and every 10th tick (~100 Hz) so the
    // hot path does not burn Mach traps re-checking `dyld_all_image_infos` at 1 kHz.
    // Anonymous executable VM-region scans are much heavier (walking the whole
    // Mach VM map), so only run them on tick 0, on dyld changes, or at a low
    // cadence (10 Hz when V8 is active, 4 Hz otherwise).
    if proc.dyld_ticks.is_multiple_of(10) {
        let anon_cadence = if v8_layout.is_some() { 100 } else { 250 };
        let scan_anon = proc.dyld_ticks.is_multiple_of(anon_cadence);
        emit_comm_and_mmaps(proc, out, tick_ns, scan_anon);
    }
    proc.dyld_ticks = proc.dyld_ticks.wrapping_add(1);

    // Enumerate thread ports and resolve their stable `(darwin_tid, tsd_base)`
    // identities BEFORE `task_suspend2` so `task_threads`, `thread_identifier_info`,
    // and scratch sizing happen while the target is still running at full speed.
    let Ok(Ok(ports)) = proc.task.with_port(sys::task_threads) else {
        return;
    };

    let mut live_count = 0_usize;
    for (port_idx, port) in ports.iter().enumerate() {
        let Ok((darwin_tid, thread_handle)) = sys::thread_identifier_info(port) else {
            continue;
        };
        if live_count == scratch.len() {
            scratch.push(ScratchThread {
                port_idx: 0,
                darwin_tid: 0,
                tsd_base: 0,
                captured: false,
                running: false,
                cpu_us: 0,
                regs: [0; AARCH64_DWARF_REGISTERS.len()],
                sp: 0,
                stack_len: 0,
                stack: vec![0_u8; config.stack_bytes],
                discovered_stack_end: None,
                interpreted_record: Vec::new(),
                resolved_py_state: 0,
            });
        }
        let Some(slot) = scratch.get_mut(live_count) else {
            break;
        };
        slot.port_idx = port_idx;
        slot.darwin_tid = darwin_tid;
        slot.tsd_base = thread_handle & !7;
        slot.captured = false;
        slot.running =
            sys::thread_basic_info(port).is_ok_and(|info| info.run_state == TH_STATE_RUNNING);
        slot.interpreted_record.clear();
        slot.resolved_py_state = 0;
        slot.discovered_stack_end = None;
        live_count += 1;
    }

    // Each sample's time is of the moment it describes.
    let mut taken_ns = tick_ns;
    let suspend_start = Instant::now();
    let _ = proc.task.with_port(|task_port| {
        let Ok(_suspend) = sys::suspend_task(task_port) else {
            return;
        };
        taken_ns = sys::monotonic_ns();
        proc.memory.borrow_mut().forget();

        for slot in scratch.iter_mut().take(live_count) {
            let Some(port) = ports.get(slot.port_idx) else {
                continue;
            };
            let Ok(basic) = sys::thread_basic_info(port) else {
                continue;
            };
            slot.cpu_us = basic.user_time_us.saturating_add(basic.system_time_us);
            let prev = proc.threads.get(&slot.darwin_tid);
            if !slot.running || prev.is_some_and(|p| p.prev_cpu_us == slot.cpu_us) {
                // Either the thread is not running right now (leave its CPU delta
                // banked for the next tick that catches it on-CPU), or it has not
                // accumulated any CPU time since its last sample.
                slot.captured = true;
                continue;
            }
            let Ok(arm) = sys::thread_get_state64(port) else {
                continue;
            };
            for i in 0..29 {
                if let (Some(dst), Some(&src)) = (slot.regs.get_mut(i), arm.x.get(i)) {
                    *dst = src;
                }
            }
            if let Some(dst) = slot.regs.get_mut(29) {
                *dst = arm.fp;
            }
            if let Some(dst) = slot.regs.get_mut(30) {
                *dst = arm.lr;
            }
            if let Some(dst) = slot.regs.get_mut(31) {
                *dst = arm.sp;
            }
            if let Some(dst) = slot.regs.get_mut(32) {
                *dst = arm.pc;
            }
            slot.sp = arm.sp;
            slot.captured = true;

            if slot.stack.len() != config.stack_bytes {
                slot.stack.resize(config.stack_bytes, 0);
            }
            let known_end = prev.map_or(0, |p| p.stack_end);
            // On Darwin arm64, `pthread_create` places `pthread_t` (`tsd_base`)
            // immediately above the top of the thread's stack, so clamping stack
            // reads at `tsd_base` avoids copying ~16 KiB past the stack top and
            // prevents guard-page read fallbacks from tick 1.
            let effective_end = if known_end > arm.sp && known_end - arm.sp <= 2 * 1024 * 1024 {
                known_end
            } else if slot.tsd_base > arm.sp && slot.tsd_base - arm.sp <= 2 * 1024 * 1024 {
                slot.discovered_stack_end = Some(slot.tsd_base);
                slot.tsd_base
            } else {
                0
            };
            let max_len = if effective_end > arm.sp {
                let rem = usize::try_from(effective_end - arm.sp).unwrap_or(config.stack_bytes);
                config.stack_bytes.min(rem)
            } else {
                config.stack_bytes
            };
            let limit = max_len.min(slot.stack.len());
            let copied = slot.stack.get_mut(..limit).map_or(0, |dst| {
                MacosTask::read_stack_from_port(task_port, arm.sp, dst)
            });
            slot.stack_len = copied;
            if copied > 0 && copied < max_len {
                slot.discovered_stack_end = Some(arm.sp.saturating_add(copied as u64));
            } else if copied == 0 && known_end != 0 {
                slot.discovered_stack_end = Some(0);
            }
            let stack = slot.stack.get(..slot.stack_len).unwrap_or_default();
            let fetch = |address: u64, into: &mut [u8]| {
                sys::mach_vm_read(task_port, address, into).is_ok_and(|n| n == into.len())
            };
            let read = |address: u64, into: &mut [u8]| {
                let mut memory = proc.memory.borrow_mut();
                memory.read((slot.sp, stack), address, into, &fetch)
            };
            if let Some(ref layout) = py_layout {
                let known_state = prev.map_or(0, |p| p.py_state);
                let capture_tid = prev.map_or(proc.pid, |p| p.capture_tid);
                slot.resolved_py_state = interpreted_walk::walk_python(
                    layout,
                    capture_tid,
                    proc.pid,
                    slot.darwin_tid,
                    known_state,
                    &read,
                    &mut slot.interpreted_record,
                );
            } else if let Some(ref layout) = v8_layout {
                let capture_tid = prev.map_or(proc.pid, |p| p.capture_tid);
                interpreted_walk::walk_v8(
                    layout,
                    interpreted_walk::V8WalkThread {
                        capture_tid,
                        pid: proc.pid,
                        fp: arm.fp,
                        pc: arm.pc,
                        tsd_base: slot.tsd_base,
                    },
                    &read,
                    &mut slot.interpreted_record,
                );
            } else if let Some(ref layout) = go_layout {
                interpreted_walk::read_go_stacks(
                    layout,
                    interpreted_walk::GoThreadAt {
                        capture_tid: prev.map_or(proc.pid, |p| p.capture_tid),
                        pid: proc.pid,
                        sp: arm.sp,
                        tsd_base: slot.tsd_base,
                    },
                    config.stack_bytes,
                    &read,
                    &mut slot.interpreted_record,
                );
            }
        }
        // `_suspend` drops right here -> `task_resume2` BEFORE port metadata & deallocation!
    });
    let suspend_ns = u64::try_from(suspend_start.elapsed().as_nanos()).unwrap_or(u64::MAX);
    // Re-check `run_state` immediately after `task_resume2`: if a thread slipped
    // into a blocking wait (e.g. `__semwait_signal` / `kevent`) in the gap
    // between the pre-suspend check and `task_suspend2`, it resumes
    // `TH_STATE_WAITING`, so leave its CPU delta banked for the next on-CPU hit.
    for slot in scratch.iter_mut().take(live_count) {
        if slot.running
            && slot.captured
            && let Some(port) = ports.get(slot.port_idx)
        {
            slot.running =
                sys::thread_basic_info(port).is_ok_and(|info| info.run_state == TH_STATE_RUNNING);
        }
    }
    if let Ok(mut samples) = shared.suspend_ns_samples.lock()
        && samples.len() < 4096
    {
        samples.push(suspend_ns);
    }

    emit_code_just_seen(
        proc,
        scratch.get(..live_count).unwrap_or_default(),
        out,
        tick_ns,
    );

    // Outside the suspend window: query thread CPU usage, emit Switch/Comm/Sample/Exit,
    // and drop `ports` (`mach_port_deallocate`) while the target is running.
    let mut seen_tids = BTreeSet::new();
    for (idx, item) in scratch.iter().take(live_count).enumerate() {
        if !item.captured {
            continue;
        }
        let Some(port) = ports.get(item.port_idx) else {
            continue;
        };
        let darwin_tid = item.darwin_tid;
        let cpu_us = item.cpu_us;
        seen_tids.insert(darwin_tid);
        let is_leader = idx == 0 && proc.threads.is_empty();
        let capture_tid = shared.tid_map.map(proc.pid, darwin_tid, is_leader).get();
        let first_sample = !proc.threads.contains_key(&darwin_tid);
        let entry = proc
            .threads
            .entry(darwin_tid)
            .or_insert_with(|| ThreadState {
                capture_tid,
                prev_cpu_us: cpu_us,
                was_running: item.running,
                ..ThreadState::default()
            });
        if !entry.name_emitted {
            if let Some(name) = sys::thread_extended_name(port)
                && !name.is_empty()
            {
                out.push(SampleEvent::Comm {
                    pid: Pid::new(proc.pid),
                    tid: Tid::new(entry.capture_tid),
                    name: name.into_bytes(),
                    exec: false,
                    time: taken_ns,
                });
            }
            entry.name_emitted = true;
        }

        let cpu_delta_us = cpu_us.saturating_sub(entry.prev_cpu_us);
        let on_cpu = item.running && (first_sample || cpu_delta_us > 0);
        if on_cpu {
            entry.prev_cpu_us = cpu_us;
        }

        if item.resolved_py_state != 0 {
            entry.py_state = item.resolved_py_state;
        }
        if let Some(new_end) = item.discovered_stack_end {
            entry.stack_end = new_end;
        }
        if config.switches {
            if !on_cpu && (first_sample || entry.was_running) {
                out.push(SampleEvent::Switch {
                    pid: Pid::new(proc.pid),
                    tid: Tid::new(entry.capture_tid),
                    time: taken_ns,
                    out: true,
                    preempted: false,
                });
            } else if on_cpu && !entry.was_running {
                out.push(SampleEvent::Switch {
                    pid: Pid::new(proc.pid),
                    tid: Tid::new(entry.capture_tid),
                    time: taken_ns,
                    out: false,
                    preempted: false,
                });
            }
        }
        entry.was_running = on_cpu;

        if on_cpu {
            let period_ns = if cpu_delta_us > 0 {
                cpu_delta_us.saturating_mul(1_000)
            } else {
                wall_dt_ns
            };
            let stack_slice = item.stack.get(..item.stack_len).unwrap_or_default();
            if !item.interpreted_record.is_empty() {
                // Ensure `RawRecord.tid` (offset 8..12) matches `entry.capture_tid`.
                let mut payload = item.interpreted_record.clone();
                if let Some(tid_slot) = payload.get_mut(8..12) {
                    tid_slot.copy_from_slice(&entry.capture_tid.to_le_bytes());
                }
                out.push(SampleEvent::Output {
                    pid: Pid::new(proc.pid),
                    tid: Tid::new(entry.capture_tid),
                    time: taken_ns,
                    cpu: 0,
                    data: payload,
                });
            }
            out.push(SampleEvent::Sample(Box::new(OwnedSample::aarch64(
                CLOCK_EVENT_ID,
                proc.pid,
                entry.capture_tid,
                taken_ns,
                0,
                period_ns,
                &item.regs,
                stack_slice,
            ))));
            shared.counted.fetch_add(period_ns, Ordering::Relaxed);
        }
    }

    let gone: Vec<(u64, u32)> = proc
        .threads
        .iter()
        .filter(|(tid, _)| !seen_tids.contains(tid))
        .map(|(&tid, st)| (tid, st.capture_tid))
        .collect();
    for (darwin_tid, capture_tid) in gone {
        proc.threads.remove(&darwin_tid);
        out.push(SampleEvent::Exit {
            pid: Pid::new(proc.pid),
            tid: Tid::new(capture_tid),
            time: taken_ns,
        });
    }
}
