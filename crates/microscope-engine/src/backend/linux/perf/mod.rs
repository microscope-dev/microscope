pub mod decode;
pub mod jit;
mod lease;
mod precision;
pub mod sys;

pub use precision::{PreciseLevel, SamplingPrecision, is_hardware_fallback_error};

use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::path::PathBuf;
use std::process::{Command, ExitStatus};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use nix::libc;

use super::modules::{ModuleMapping, identify_mapped_module};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Clock {
        period: Duration,
    },

    Event {
        kind: u32,
        config: u64,
        period: u64,
        freq: bool,
    },

    Breakpoint {
        address: u64,
        period: u64,
    },

    Mappings,
}

/// `TopDown` Level-1 (and optional Level-2) pipeline breakdown percentages.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TopDown {
    pub retiring: f64,
    pub bad_speculation: f64,
    pub frontend_bound: f64,
    pub backend_bound: f64,
    pub smt_contention: Option<f64>,
    pub backend_memory_bound: Option<f64>,
    pub backend_cpu_bound: Option<f64>,
}

/// Snapshot of opportunistic hardware PMU counters collected alongside a recording.
#[derive(Debug, Clone, Default)]
pub struct PmuCounts {
    pub cycles: Option<u64>,
    pub instructions: Option<u64>,
    pub branches: Option<u64>,
    pub branch_misses: Option<u64>,
    pub cache_references: Option<u64>,
    pub cache_misses: Option<u64>,
    pub topdown: Option<TopDown>,
    pub topdown_note: Option<String>,
}

#[derive(Debug)]
enum TopDownBackend {
    AmdZen {
        dispatch_width: u64,
        cycles: Vec<OwnedFd>,
        ret_ops: Vec<OwnedFd>,
        disp_ops: Vec<OwnedFd>,
        frontend_stalls: Vec<OwnedFd>,
        backend_stalls: Vec<OwnedFd>,
        smt_stalls: Vec<OwnedFd>,
        not_complete: Vec<OwnedFd>,
        load_not_complete: Vec<OwnedFd>,
    },
    IntelTma {
        slots: Vec<OwnedFd>,
        retiring: Vec<OwnedFd>,
        bad_spec: Vec<OwnedFd>,
        frontend: Vec<OwnedFd>,
        backend: Vec<OwnedFd>,
        mem_bound: Vec<OwnedFd>,
    },
}

/// Opportunistic non-sampling hardware PMU counters (`cycles`, `instructions`,
/// `branches`, `branch-misses`, `cache-references`, `cache-misses`, plus
/// optional `TopDown` L1 pipeline counters) attached alongside a recording.
#[derive(Debug, Default)]
pub struct PmuCounters {
    cycles: Vec<OwnedFd>,
    instructions: Vec<OwnedFd>,
    branches: Vec<OwnedFd>,
    branch_misses: Vec<OwnedFd>,
    cache_references: Vec<OwnedFd>,
    cache_misses: Vec<OwnedFd>,
    topdown: Option<TopDownBackend>,
    topdown_note: Option<String>,
}

impl PmuCounters {
    #[must_use]
    pub fn open_opportunistic(
        pid: u32,
        enable_on_exec: bool,
        exclude_kernel: bool,
        topdown: bool,
    ) -> Self {
        Self::open_for_tids(&[pid], enable_on_exec, exclude_kernel, topdown)
    }

    /// Opens PMU counters across every existing thread of `pid` and its
    /// descendants so attached multi-threaded targets measure all threads.
    /// Skips opening per-thread PMU counters if the process exceeds 128 threads
    /// to avoid exhausting file descriptors before BPF/syscall setup.
    #[must_use]
    pub fn open_for_process(pid: u32, exclude_kernel: bool, topdown: bool) -> Self {
        const MAX_PMU_ATTACH_THREADS: usize = 128;
        let mut tids = Vec::new();
        for proc_pid in std::iter::once(pid).chain(descendants(pid)) {
            if let Ok(found) = threads(proc_pid) {
                tids.extend(found);
            }
        }
        tids.sort_unstable();
        tids.dedup();
        if tids.is_empty() || tids.len() > MAX_PMU_ATTACH_THREADS {
            return Self {
                topdown_note: (topdown && tids.len() > MAX_PMU_ATTACH_THREADS).then(|| {
                    format!(
                        "TopDown skipped: process has {} threads (limit {MAX_PMU_ATTACH_THREADS})",
                        tids.len()
                    )
                }),
                ..Self::default()
            };
        }
        Self::open_for_tids(&tids, false, exclude_kernel, topdown)
    }

    fn open_for_tids(
        tids: &[u32],
        enable_on_exec: bool,
        exclude_kernel: bool,
        topdown: bool,
    ) -> Self {
        let open_hw = |config: u64| -> Vec<OwnedFd> {
            tids.iter()
                .filter_map(|&tid| {
                    sys::open_counter(
                        tid,
                        sys::TYPE_HARDWARE,
                        config,
                        enable_on_exec,
                        exclude_kernel,
                    )
                    .ok()
                })
                .collect()
        };
        let (td, topdown_note) = if topdown {
            match open_topdown_for_tids(tids, enable_on_exec, exclude_kernel) {
                Ok(backend) => (Some(backend), None),
                Err(reason) => (None, Some(reason)),
            }
        } else {
            (None, None)
        };
        Self {
            cycles: open_hw(sys::COUNT_HW_CPU_CYCLES),
            instructions: open_hw(sys::COUNT_HW_INSTRUCTIONS),
            branches: open_hw(sys::COUNT_HW_BRANCH_INSTRUCTIONS),
            branch_misses: open_hw(sys::COUNT_HW_BRANCH_MISSES),
            cache_references: open_hw(sys::COUNT_HW_CACHE_REFERENCES),
            cache_misses: open_hw(sys::COUNT_HW_CACHE_MISSES),
            topdown: td,
            topdown_note,
        }
    }

    pub fn disable(&self) {
        let all = self
            .cycles
            .iter()
            .chain(&self.instructions)
            .chain(&self.branches)
            .chain(&self.branch_misses)
            .chain(&self.cache_references)
            .chain(&self.cache_misses);
        for fd in all {
            let _ = sys::enable(fd, false);
        }
        match &self.topdown {
            Some(TopDownBackend::AmdZen {
                cycles,
                ret_ops,
                disp_ops,
                frontend_stalls,
                backend_stalls,
                smt_stalls,
                not_complete,
                load_not_complete,
                ..
            }) => {
                for fd in cycles
                    .iter()
                    .chain(ret_ops)
                    .chain(disp_ops)
                    .chain(frontend_stalls)
                    .chain(backend_stalls)
                    .chain(smt_stalls)
                    .chain(not_complete)
                    .chain(load_not_complete)
                {
                    let _ = sys::enable(fd, false);
                }
            }
            Some(TopDownBackend::IntelTma {
                slots,
                retiring,
                bad_spec,
                frontend,
                backend,
                mem_bound,
            }) => {
                for fd in slots
                    .iter()
                    .chain(retiring)
                    .chain(bad_spec)
                    .chain(frontend)
                    .chain(backend)
                    .chain(mem_bound)
                {
                    let _ = sys::enable(fd, false);
                }
            }
            None => {}
        }
    }

    #[must_use]
    pub fn read(&self) -> PmuCounts {
        let cycles = sum_counters(&self.cycles);
        let topdown = self
            .topdown
            .as_ref()
            .and_then(|backend| read_topdown(backend, cycles));
        PmuCounts {
            cycles,
            instructions: sum_counters(&self.instructions),
            branches: sum_counters(&self.branches),
            branch_misses: sum_counters(&self.branch_misses),
            cache_references: sum_counters(&self.cache_references),
            cache_misses: sum_counters(&self.cache_misses),
            topdown,
            topdown_note: self.topdown_note.clone(),
        }
    }
}

fn sum_counters(fds: &[OwnedFd]) -> Option<u64> {
    if fds.is_empty() {
        return None;
    }
    let mut total = 0_u64;
    let mut any = false;
    for fd in fds {
        if let Ok(value) = sys::read_counter(fd) {
            total = total.saturating_add(value);
            any = true;
        }
    }
    any.then_some(total)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "TopDown L1/L2 percentages need no more precision than f64's"
)]
fn read_topdown(backend: &TopDownBackend, fallback_cycles: Option<u64>) -> Option<TopDown> {
    match backend {
        TopDownBackend::AmdZen {
            dispatch_width,
            cycles: td_cycles,
            ret_ops,
            disp_ops,
            frontend_stalls,
            backend_stalls,
            smt_stalls,
            not_complete,
            load_not_complete,
        } => {
            let slots = sum_counters(td_cycles)
                .or(fallback_cycles)
                .map(|c| c.saturating_mul(*dispatch_width))
                .filter(|&s| s > 0)?;
            let (ret, disp, fe, be) = (
                sum_counters(ret_ops)?,
                sum_counters(disp_ops)?,
                sum_counters(frontend_stalls)?,
                sum_counters(backend_stalls)?,
            );
            let denom = slots as f64;
            let smt = sum_counters(smt_stalls).map(|s| (s as f64 * 100.0 / denom).max(0.0));
            let backend_bound = (be as f64 * 100.0 / denom).max(0.0);
            let (backend_memory_bound, backend_cpu_bound) = compute_amd_backend_l2(
                backend_bound,
                sum_counters(load_not_complete),
                sum_counters(not_complete),
            );
            Some(TopDown {
                retiring: (ret as f64 * 100.0 / denom).max(0.0),
                bad_speculation: (disp.saturating_sub(ret) as f64 * 100.0 / denom).max(0.0),
                frontend_bound: (fe as f64 * 100.0 / denom).max(0.0),
                backend_bound,
                smt_contention: smt,
                backend_memory_bound,
                backend_cpu_bound,
            })
        }
        TopDownBackend::IntelTma {
            slots,
            retiring,
            bad_spec,
            frontend,
            backend,
            mem_bound,
        } => {
            let slots = sum_counters(slots).filter(|&s| s > 0)?;
            let (ret, bad, fe, be) = (
                sum_counters(retiring)?,
                sum_counters(bad_spec)?,
                sum_counters(frontend)?,
                sum_counters(backend)?,
            );
            let denom = slots as f64;
            let backend_bound = (be as f64 * 100.0 / denom).max(0.0);
            let (backend_memory_bound, backend_cpu_bound) =
                compute_intel_backend_l2(backend_bound, sum_counters(mem_bound), slots);
            Some(TopDown {
                retiring: (ret as f64 * 100.0 / denom).max(0.0),
                bad_speculation: (bad as f64 * 100.0 / denom).max(0.0),
                frontend_bound: (fe as f64 * 100.0 / denom).max(0.0),
                backend_bound,
                smt_contention: None,
                backend_memory_bound,
                backend_cpu_bound,
            })
        }
    }
}

/// Computes AMD Zen 4/5 `PipelineL2` Backend Memory vs. Core Bound split from
/// `ex_no_retire.load_not_complete` / `ex_no_retire.not_complete`.
#[expect(
    clippy::cast_precision_loss,
    reason = "TopDown L2 percentages need no more precision than f64's"
)]
fn compute_amd_backend_l2(
    backend_bound: f64,
    load_not_complete: Option<u64>,
    not_complete: Option<u64>,
) -> (Option<f64>, Option<f64>) {
    let (Some(load), Some(total)) = (load_not_complete, not_complete.filter(|&n| n > 0)) else {
        return (None, None);
    };
    let ratio = (load as f64 / total as f64).clamp(0.0, 1.0);
    let mem = (backend_bound * ratio).max(0.0);
    let core = (backend_bound * (1.0 - ratio)).max(0.0);
    (Some(mem), Some(core))
}

/// Computes Intel TMA Level-2 Backend Memory vs. Core Bound split from
/// `topdown-mem-bound` / `slots`.
#[expect(
    clippy::cast_precision_loss,
    reason = "TopDown L2 percentages need no more precision than f64's"
)]
fn compute_intel_backend_l2(
    backend_bound: f64,
    mem_bound: Option<u64>,
    slots: u64,
) -> (Option<f64>, Option<f64>) {
    let Some(mem) = mem_bound.filter(|_| slots > 0) else {
        return (None, None);
    };
    let mem_pct = (mem as f64 * 100.0 / slots as f64).clamp(0.0, backend_bound.max(0.0));
    let core_pct = (backend_bound - mem_pct).max(0.0);
    (Some(mem_pct), Some(core_pct))
}

fn cpu_vendor_family_model() -> Option<(String, u32, u32)> {
    let text = std::fs::read_to_string("/proc/cpuinfo").ok()?;
    let mut vendor = None;
    let mut family = None;
    let mut model = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        match key.trim() {
            "vendor_id" if vendor.is_none() => vendor = Some(value.trim().to_owned()),
            "cpu family" if family.is_none() => family = value.trim().parse::<u32>().ok(),
            "model" if model.is_none() => model = value.trim().parse::<u32>().ok(),
            _ => {}
        }
        if vendor.is_some() && family.is_some() && model.is_some() {
            break;
        }
    }
    Some((vendor?, family?, model?))
}

fn parse_intel_sysfs_pmu_config(pmu: &str, name: &str) -> Option<u64> {
    let path = format!("/sys/bus/event_source/devices/{pmu}/events/{name}");
    let text = std::fs::read_to_string(path).ok()?;
    let mut event: u64 = 0;
    let mut umask: u64 = 0;
    let mut saw_event = false;
    for part in text.trim().split(',') {
        let (k, v) = part.split_once('=')?;
        let raw = v
            .trim()
            .strip_prefix("0x")
            .or_else(|| v.trim().strip_prefix("0X"))
            .and_then(|hex| u64::from_str_radix(hex, 16).ok())
            .or_else(|| v.trim().parse::<u64>().ok())?;
        match k.trim() {
            "event" => {
                event = raw;
                saw_event = true;
            }
            "umask" => umask = raw,
            _ => return None,
        }
    }
    saw_event.then_some((event & 0xff) | ((umask & 0xff) << 8))
}

#[expect(
    clippy::too_many_lines,
    reason = "probing and opening grouped AMD Zen 4/5 and Intel ICL+/hybrid TopDown L1 counters"
)]
fn open_topdown_for_tids(
    tids: &[u32],
    enable_on_exec: bool,
    exclude_kernel: bool,
) -> Result<TopDownBackend, String> {
    let Some((vendor, family, model)) = cpu_vendor_family_model() else {
        return Err(
            "TopDown unavailable: could not identify host CPU from /proc/cpuinfo".to_owned(),
        );
    };
    if vendor == "AuthenticAMD" {
        // AMD PPR Family 19h (Zen 4) / Family 1Ah (Zen 5) PipelineL1 & L2 raw encodings.
        // Group 1: {cycles (leader), ex_ret_ops, de_src_op_disp.all, frontend_stalls,
        // backend_stalls} fits in 5 of 6 general PMCs so all four L1 components
        // come from the exact same scheduled time window.
        // Group 2: {ex_no_retire.not_complete (leader), ex_no_retire.load_not_complete}
        // shares a 2-counter group so the Memory/Core ratio is multiplexing-invariant.
        const EX_RET_OPS: u64 = 0x00c1;
        const DE_SRC_OP_DISP_ALL: u64 = 0x07aa;
        const DE_NO_DISP_FRONTEND: u64 = (1_u64 << 32) | 0x01a0;
        const DE_NO_DISP_BACKEND: u64 = (1_u64 << 32) | 0x1ea0;
        const DE_NO_DISP_SMT: u64 = (1_u64 << 32) | 0x60a0;
        const EX_NO_RETIRE_NOT_COMPLETE: u64 = 0x02d6;
        const EX_NO_RETIRE_LOAD_NOT_COMPLETE: u64 = 0xa2d6;

        let dispatch_width = match family {
            26 => 8,                                               // AMD Zen 5 (Family 1Ah)
            25 if matches!(model, 0x10..=0x1f | 0x60..=0xaf) => 6, // AMD Zen 4 (Family 19h)
            _ => {
                return Err(format!(
                    "TopDown unavailable on AMD family {family:#x} model {model:#x} (requires Zen 4 or Zen 5)"
                ));
            }
        };

        let mut cycles = Vec::new();
        let mut ret_ops = Vec::new();
        let mut disp_ops = Vec::new();
        let mut frontend_stalls = Vec::new();
        let mut backend_stalls = Vec::new();
        let mut smt_stalls = Vec::new();
        let mut not_complete = Vec::new();
        let mut load_not_complete = Vec::new();
        for &tid in tids {
            let Ok(leader) = sys::open_counter_in_group(
                tid,
                sys::TYPE_HARDWARE,
                sys::COUNT_HW_CPU_CYCLES,
                -1,
                enable_on_exec,
                exclude_kernel,
            ) else {
                continue;
            };
            let gfd = leader.as_raw_fd();
            if let (Ok(r), Ok(d), Ok(f), Ok(b)) = (
                sys::open_counter_in_group(
                    tid,
                    sys::TYPE_RAW,
                    EX_RET_OPS,
                    gfd,
                    false,
                    exclude_kernel,
                ),
                sys::open_counter_in_group(
                    tid,
                    sys::TYPE_RAW,
                    DE_SRC_OP_DISP_ALL,
                    gfd,
                    false,
                    exclude_kernel,
                ),
                sys::open_counter_in_group(
                    tid,
                    sys::TYPE_RAW,
                    DE_NO_DISP_FRONTEND,
                    gfd,
                    false,
                    exclude_kernel,
                ),
                sys::open_counter_in_group(
                    tid,
                    sys::TYPE_RAW,
                    DE_NO_DISP_BACKEND,
                    gfd,
                    false,
                    exclude_kernel,
                ),
            ) {
                cycles.push(leader);
                ret_ops.push(r);
                disp_ops.push(d);
                frontend_stalls.push(f);
                backend_stalls.push(b);
                if let Ok(s) = sys::open_counter(
                    tid,
                    sys::TYPE_RAW,
                    DE_NO_DISP_SMT,
                    enable_on_exec,
                    exclude_kernel,
                ) {
                    smt_stalls.push(s);
                }
                if let Ok(nc) = sys::open_counter_in_group(
                    tid,
                    sys::TYPE_RAW,
                    EX_NO_RETIRE_NOT_COMPLETE,
                    -1,
                    enable_on_exec,
                    exclude_kernel,
                ) && let Ok(lnc) = sys::open_counter_in_group(
                    tid,
                    sys::TYPE_RAW,
                    EX_NO_RETIRE_LOAD_NOT_COMPLETE,
                    nc.as_raw_fd(),
                    false,
                    exclude_kernel,
                ) {
                    not_complete.push(nc);
                    load_not_complete.push(lnc);
                }
            }
        }
        if cycles.is_empty() {
            return Err(
                "TopDown unavailable: kernel refused Zen PipelineL1 PMU counters".to_owned(),
            );
        }
        return Ok(TopDownBackend::AmdZen {
            dispatch_width,
            cycles,
            ret_ops,
            disp_ops,
            frontend_stalls,
            backend_stalls,
            smt_stalls,
            not_complete,
            load_not_complete,
        });
    }

    if vendor == "GenuineIntel" {
        let pmu_candidates: &[(&str, Option<u32>)] = &[
            (
                "cpu_core",
                std::fs::read_to_string("/sys/bus/event_source/devices/cpu_core/type")
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok()),
            ),
            ("cpu", Some(sys::TYPE_RAW)),
        ];
        for &(pmu, kind) in pmu_candidates {
            let Some(kind) = kind else {
                continue;
            };
            let (Some(slots_cfg), Some(ret_cfg), Some(bad_cfg), Some(fe_cfg), Some(be_cfg)) = (
                parse_intel_sysfs_pmu_config(pmu, "slots"),
                parse_intel_sysfs_pmu_config(pmu, "topdown-retiring"),
                parse_intel_sysfs_pmu_config(pmu, "topdown-bad-spec"),
                parse_intel_sysfs_pmu_config(pmu, "topdown-fe-bound"),
                parse_intel_sysfs_pmu_config(pmu, "topdown-be-bound"),
            ) else {
                continue;
            };
            let mem_cfg = parse_intel_sysfs_pmu_config(pmu, "topdown-mem-bound");
            let mut slots = Vec::new();
            let mut retiring = Vec::new();
            let mut bad_spec = Vec::new();
            let mut frontend = Vec::new();
            let mut backend = Vec::new();
            let mut mem_bound = Vec::new();
            for &tid in tids {
                let Ok(leader) = sys::open_counter_in_group(
                    tid,
                    kind,
                    slots_cfg,
                    -1,
                    enable_on_exec,
                    exclude_kernel,
                ) else {
                    continue;
                };
                let gfd = leader.as_raw_fd();
                if let (Ok(r), Ok(b), Ok(f), Ok(e)) = (
                    sys::open_counter_in_group(tid, kind, ret_cfg, gfd, false, exclude_kernel),
                    sys::open_counter_in_group(tid, kind, bad_cfg, gfd, false, exclude_kernel),
                    sys::open_counter_in_group(tid, kind, fe_cfg, gfd, false, exclude_kernel),
                    sys::open_counter_in_group(tid, kind, be_cfg, gfd, false, exclude_kernel),
                ) {
                    if let Some(mcfg) = mem_cfg
                        && let Ok(m) =
                            sys::open_counter_in_group(tid, kind, mcfg, gfd, false, exclude_kernel)
                    {
                        mem_bound.push(m);
                    }
                    slots.push(leader);
                    retiring.push(r);
                    bad_spec.push(b);
                    frontend.push(f);
                    backend.push(e);
                }
            }
            if !slots.is_empty() {
                if mem_bound.len() != slots.len() {
                    mem_bound.clear();
                }
                return Ok(TopDownBackend::IntelTma {
                    slots,
                    retiring,
                    bad_spec,
                    frontend,
                    backend,
                    mem_bound,
                });
            }
        }
        return Err(
            "TopDown unavailable: Intel TMA slots/topdown-* events not exposed by kernel PMU"
                .to_owned(),
        );
    }

    Err(format!(
        "TopDown unavailable on unsupported CPU vendor {vendor:?}"
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventOptions {
    pub source: Source,

    /// Optional additional sampling sources multiplexed into the same per-CPU
    /// rings (indexed 1, 2, ... in recorded `sample_events`).
    pub extra_sources: Vec<Source>,

    pub stack_bytes: u32,

    pub kernel: bool,

    pub ring_pages: usize,

    pub switches: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(
        "the kernel does not let this user sample the program (perf_event_paranoid is {paranoid}): {error}\n  \
         Grant profiling capabilities once:\n    \
         {}\n  \
         Add cap_sys_ptrace if attaching to another user's process or using --snapshots.\n  \
         Or lower kernel.perf_event_paranoid, or run in a unit with AmbientCapabilities=CAP_BPF CAP_PERFMON.",
        super::syscalls::bpf::setcap_command()
    )]
    Denied {
        paranoid: String,
        error: std::io::Error,
    },

    #[error("opening a perf event on CPU {cpu} failed: {error}")]
    Event { cpu: u32, error: std::io::Error },

    #[error(
        "hardware PMU counter is unavailable on this host/VM (try --event cpu-clock or --event page-faults): {error}"
    )]
    HardwareUnavailable { error: std::io::Error },

    #[error("mapping a perf ring failed: {0}")]
    Ring(std::io::Error),

    #[error(
        "this user's memory for perf rings is in use: {pages} pages per CPU, the fewest that hold two samples, do not fit"
    )]
    RingBudget { pages: usize },

    #[error("creating the perf reader's wakeup failed: {0}")]
    Handoff(std::io::Error),

    #[error("reading the online CPUs failed: {0}")]
    Cpus(std::io::Error),

    #[error("invalid --cpu selection: {0}")]
    CpuRequest(String),

    #[error("pinning the target to CPUs {cpus} failed: {error}")]
    Pin { cpus: String, error: std::io::Error },

    #[error("the process cannot be read: {0}")]
    NoProcess(std::io::Error),

    #[error(
        "sampling {threads} threads on {cpus} CPUs takes {events} events, more than the budget of {budget}"
    )]
    TooManyEvents {
        threads: usize,
        cpus: usize,
        events: usize,
        budget: usize,
    },
}

#[derive(Debug)]
pub struct Events {
    rings: Vec<sys::Ring>,
    pages: usize,

    buffered: Option<Mutex<Queue>>,

    pause_on_full: bool,

    queue_bytes: usize,

    shortened: AtomicU64,

    reader_wait: Duration,
    reader_cpu: AtomicU64,
    handed: OwnedFd,

    cpus: Vec<u32>,

    followers: Vec<OwnedFd>,

    extra_samplers: Vec<OwnedFd>,

    event_ids: Vec<(u64, u32)>,

    raw_ids: Vec<u64>,

    precisions: Vec<SamplingPrecision>,

    sideband: Vec<OwnedFd>,

    gate: Mutex<Gate>,

    _lease: lease::Lease,
}

const QUEUE_BYTES: usize = 64 * 1024 * 1024;

const SHORT_STACK_BYTES: usize = 512;

const BLOCK_BYTES: usize = 4 * 1024 * 1024;

const FREE_BLOCKS: usize = QUEUE_BYTES / BLOCK_BYTES;

#[derive(Debug, Default)]
pub struct Blocks {
    pub filled: Vec<Vec<u8>>,
    pub emptied: Vec<Vec<u8>>,
}

#[derive(Debug, Default)]
struct Queue {
    blocks: Vec<Vec<u8>>,

    bytes: usize,

    free: Vec<Vec<u8>>,
}

impl Queue {
    #[expect(
        clippy::indexing_slicing,
        reason = "a block is pushed when there is none, so the last exists"
    )]
    fn room(&mut self, room: usize, block: usize) -> &mut Vec<u8> {
        debug_assert!(room <= block, "{room} bytes do not fit a block of {block}");
        if self
            .blocks
            .last()
            .is_none_or(|last| last.capacity() - last.len() < room)
        {
            let mut next = self.free.pop().unwrap_or_default();
            next.clear();
            next.reserve(block);
            self.blocks.push(next);
        }

        let last = self.blocks.len() - 1;
        &mut self.blocks[last]
    }

    fn drain_ring(&mut self, ring: &sys::Ring, room: usize, block: usize) {
        let into = self.room(room, block);
        let (at, capacity) = (into.as_ptr(), into.capacity());
        let drained = ring.drain(into);
        debug_assert!(
            into.as_ptr() == at && into.capacity() == capacity,
            "a block grew, so its records were copied again"
        );
        self.bytes += drained;
    }

    fn take_back(&mut self, emptied: &mut Vec<Vec<u8>>) {
        for mut block in emptied.drain(..) {
            if self.free.len() < FREE_BLOCKS {
                block.clear();
                self.free.push(block);
            }
        }
    }

    fn hand_on(&mut self, filled: &mut Vec<Vec<u8>>) -> usize {
        for block in self.blocks.drain(..) {
            if block.is_empty() {
                self.free.push(block);
            } else {
                filled.push(block);
            }
        }
        std::mem::take(&mut self.bytes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    Snapshot,

    Behind,

    Ended,

    Budget,
}

/// Bitmask of active pause reasons (`Hold`); sampling stays disabled until all holders release.
///
/// Tracks `[start, end]` intervals while `Hold::Behind` is set so profile analysis can account
/// for backpressure pauses.
#[derive(Debug, Default)]
struct Gate {
    held: u8,

    behind: Option<u64>,
    spans: Vec<(u64, u64)>,
}

impl Gate {
    fn hold(&mut self, who: Hold, held: bool, now: u64) -> Option<bool> {
        debug_assert_ne!(self.holds(who), held, "{who:?} held or let go twice");
        debug_assert!(
            held || who != Hold::Ended,
            "sampling resumed after it ended"
        );

        let was = self.held == 0;
        self.held ^= 1 << who as u8;
        if who == Hold::Behind {
            if held {
                self.behind = Some(now);
            } else if let Some(since) = self.behind.take() {
                self.spans.push((since, now));
            }
        }

        let on = self.held == 0;
        (on != was).then_some(on)
    }

    const fn holds(&self, who: Hold) -> bool {
        self.held & 1 << who as u8 != 0
    }

    fn take_spans(&mut self, until: Option<u64>) -> Vec<(u64, u64)> {
        if let Some(until) = until
            && let Some(since) = self.behind.take()
        {
            self.spans.push((since, until.max(since)));
        }

        std::mem::take(&mut self.spans)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pass {
    Wait,

    Drain { behind: bool, shorten: bool },
}

impl Pass {
    const fn of(queued: usize, limit: usize, pause_on_full: bool, shortens: bool) -> Self {
        let full = queued >= limit;
        if full && !pause_on_full {
            return Self::Wait;
        }

        Self::Drain {
            behind: full,
            shorten: shortens && queued >= limit / 4 * 3,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub counted: u64,

    pub lost_samples: u64,

    pub lost_records: u64,

    pub untrusted: u64,

    pub shortened: u64,
}

pub const OUTPUT_SAMPLE_TYPE: u64 = sys::sample::IDENTIFIER
    | sys::sample::TID
    | sys::sample::TIME
    | sys::sample::CPU
    | sys::sample::RAW;

#[derive(Debug)]
pub struct Output {
    pub cpu: u32,
    pub fd: OwnedFd,
    pub id: u64,
}

const fn max_sample_bytes(stack_bytes: u32) -> usize {
    const FIXED: usize = 8 * 8;
    const CHAIN: usize = 8 * (1 + 127 + 8);
    const RAW_IBS: usize = 4 + 76;
    const REGISTERS: usize = 8 * (1 + decode::REGISTERS.count_ones() as usize);
    FIXED + CHAIN + RAW_IBS + REGISTERS + 16 + stack_bytes as usize
}

fn min_pages(stack_bytes: u32) -> usize {
    (2 * max_sample_bytes(stack_bytes))
        .div_ceil(sys::page_size())
        .next_power_of_two()
}

impl Events {
    pub fn open(pid: u32, options: &EventOptions) -> Result<Self, OpenError> {
        let cpus = affinity_cpus(pid).map_err(OpenError::Cpus)?;
        let leased = Leased::take(options, cpus.len(), 0);
        let full = cpus.len();
        Self::open_leased(pid, options, leased, cpus, full)
    }

    /// Opens a ring on each of `cpus`; only the first `full` get the leased pages.
    fn open_leased(
        pid: u32,
        options: &EventOptions,
        leased: Leased,
        cpus: Vec<u32>,
        full: usize,
    ) -> Result<Self, OpenError> {
        let start = sys::flag::DISABLED | sys::flag::ENABLE_ON_EXEC;
        let pid = i32::try_from(pid).map_err(|_| OpenError::Cpus(std::io::Error::other("pid")))?;
        let base_attr = attr(options, start, true);
        let OpenedRings {
            precision: primary_precision,
            rings,
            pages,
            lease,
            ..
        } = open_rings_with_precision(base_attr, pid, &cpus, full, options, leased)?;
        let sideband = match sideband_attr(options, start, true) {
            Some(attr) => into_rings(&attr, pid, &cpus, &rings)?,
            None => Vec::new(),
        };
        let mut precisions = Vec::with_capacity(1 + options.extra_sources.len());
        precisions.push(primary_precision);
        let mut raw_ids = Vec::new();
        if primary_precision == SamplingPrecision::AmdIbs {
            for ring in &rings {
                if let Ok(id) = sys::id(ring.fd()) {
                    raw_ids.push(id);
                }
            }
        }
        let mut extra_samplers = Vec::new();
        let mut event_ids = Vec::new();
        for (idx, &extra) in options.extra_sources.iter().enumerate() {
            let extra_base = source_attr(extra, options, start, true);
            let (_, extra_precision, fds) =
                into_rings_with_precision(extra_base, pid, &cpus, &rings)?;
            precisions.push(extra_precision);
            let event_index = u32::try_from(idx + 1).unwrap_or(u32::MAX);
            for fd in &fds {
                if let Ok(id) = sys::id(fd) {
                    event_ids.push((id, event_index));
                    if extra_precision == SamplingPrecision::AmdIbs {
                        raw_ids.push(id);
                    }
                }
            }
            extra_samplers.extend(fds);
        }
        record!(
            "perf events for {pid}: {} CPUs, {pages} pages each",
            rings.len()
        );

        Ok(Self {
            rings,
            pages,
            buffered: collection_buffer(options),
            pause_on_full: matches!(options.source, Source::Clock { .. }),
            queue_bytes: QUEUE_BYTES,
            shortened: AtomicU64::new(0),
            reader_wait: reader_wait(options),
            reader_cpu: AtomicU64::new(0),
            handed: sys::handoff().map_err(OpenError::Handoff)?,
            cpus,
            followers: Vec::new(),
            extra_samplers,
            event_ids,
            raw_ids,
            precisions,
            sideband,
            gate: Mutex::default(),
            _lease: lease,
        })
    }

    pub fn attach(pid: u32, options: &EventOptions, budget: usize) -> Result<Self, OpenError> {
        let cpus = affinity_cpus(pid).map_err(OpenError::Cpus)?;
        Self::attach_on(pid, options, budget, &cpus)
    }

    pub fn attach_many(
        pids: &[u32],
        inherit: bool,
        options: &EventOptions,
        budget: usize,
    ) -> Result<Self, OpenError> {
        let cpus = affinity_cpus_many(pids).map_err(OpenError::Cpus)?;
        Self::attach_starting(pids, inherit, options, budget, &cpus, 0)
    }

    fn attach_held(pid: u32, options: &EventOptions, budget: usize) -> Result<Self, OpenError> {
        let cpus = affinity_cpus(pid).map_err(OpenError::Cpus)?;
        Self::attach_starting(&[pid], true, options, budget, &cpus, sys::flag::DISABLED)
    }

    fn attach_many_held(
        pids: &[u32],
        inherit: bool,
        options: &EventOptions,
        budget: usize,
    ) -> Result<Self, OpenError> {
        let cpus = affinity_cpus_many(pids).map_err(OpenError::Cpus)?;
        Self::attach_starting(pids, inherit, options, budget, &cpus, sys::flag::DISABLED)
    }

    pub fn attach_on(
        pid: u32,
        options: &EventOptions,
        budget: usize,
        cpus: &[u32],
    ) -> Result<Self, OpenError> {
        Self::attach_starting(&[pid], true, options, budget, cpus, 0)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "loops over /proc thread discovery to attach primary, sideband, and extra sampling events"
    )]
    fn attach_starting(
        pids: &[u32],
        follow_descendants: bool,
        options: &EventOptions,
        budget: usize,
        cpus: &[u32],
        start: u64,
    ) -> Result<Self, OpenError> {
        raise_descriptor_limit();
        let base_attr = attr(options, start, follow_descendants);
        let mut attr = base_attr;
        let sideband = sideband_attr(options, 0, follow_descendants);
        let mut extra_attrs: Vec<(u32, sys::Attr)> = options
            .extra_sources
            .iter()
            .enumerate()
            .map(|(idx, &extra)| {
                (
                    u32::try_from(idx + 1).unwrap_or(u32::MAX),
                    source_attr(extra, options, start, follow_descendants),
                )
            })
            .collect();
        let per_thread = cpus.len() * (1 + usize::from(sideband.is_some()) + extra_attrs.len());
        let mut opened = std::collections::BTreeSet::new();
        let mut owner = None;

        // Re-scan `/proc` until a full pass finds no new threads or descendants, since new tasks
        // can spawn before `INHERIT` takes effect on already-attached threads.
        loop {
            let mut all_threads = Vec::new();
            let mut last_err = None;
            let mut any_ok = false;
            for &pid in pids {
                match threads(pid) {
                    Ok(ts) => {
                        any_ok = true;
                        all_threads.extend(ts);
                    }
                    Err(error) => last_err = Some(error),
                }
                if follow_descendants {
                    for child in descendants(pid) {
                        all_threads.extend(self::threads(child).unwrap_or_default());
                    }
                }
            }
            if !any_ok && opened.is_empty() {
                return Err(OpenError::NoProcess(
                    last_err.unwrap_or_else(|| std::io::Error::from_raw_os_error(libc::ESRCH)),
                ));
            }
            let new: Vec<u32> = all_threads
                .into_iter()
                .filter(|tid| !opened.contains(tid))
                .collect();
            if new.is_empty() {
                break;
            }

            let threads = opened.len() + new.len();
            if threads * per_thread > budget {
                return Err(OpenError::TooManyEvents {
                    threads,
                    cpus: cpus.len(),
                    events: threads * per_thread,
                    budget,
                });
            }

            for tid in new {
                opened.insert(tid);
                let thread = i32::try_from(tid).unwrap_or(i32::MAX);

                let Some(events) = owner.as_mut() else {
                    let leased = Leased::take(options, cpus.len(), 0);
                    match open_rings_with_precision(
                        base_attr,
                        thread,
                        cpus,
                        cpus.len(),
                        options,
                        leased,
                    ) {
                        Ok(OpenedRings {
                            attr: negotiated,
                            precision: primary_precision,
                            rings,
                            pages,
                            watermark,
                            lease,
                        }) => {
                            attr = negotiated;
                            attr.wakeup_watermark = watermark;
                            let sideband = match &sideband {
                                Some(sideband) => into_rings(sideband, thread, cpus, &rings)?,
                                None => Vec::new(),
                            };
                            let mut precisions = Vec::with_capacity(1 + extra_attrs.len());
                            precisions.push(primary_precision);
                            let mut raw_ids = Vec::new();
                            if primary_precision == SamplingPrecision::AmdIbs {
                                for ring in &rings {
                                    if let Ok(id) = sys::id(ring.fd()) {
                                        raw_ids.push(id);
                                    }
                                }
                            }
                            let mut extra_samplers = Vec::new();
                            let mut event_ids = Vec::new();
                            for (event_index, extra_attr) in &mut extra_attrs {
                                let (negotiated_extra, extra_precision, fds) =
                                    into_rings_with_precision(*extra_attr, thread, cpus, &rings)?;
                                *extra_attr = negotiated_extra;
                                precisions.push(extra_precision);
                                for fd in &fds {
                                    if let Ok(id) = sys::id(fd) {
                                        event_ids.push((id, *event_index));
                                        if extra_precision == SamplingPrecision::AmdIbs {
                                            raw_ids.push(id);
                                        }
                                    }
                                }
                                extra_samplers.extend(fds);
                            }
                            owner = Some(Self {
                                rings,
                                pages,
                                buffered: collection_buffer(options),
                                pause_on_full: matches!(options.source, Source::Clock { .. }),
                                queue_bytes: QUEUE_BYTES,
                                shortened: AtomicU64::new(0),
                                reader_wait: reader_wait(options),
                                reader_cpu: AtomicU64::new(0),
                                handed: sys::handoff().map_err(OpenError::Handoff)?,
                                cpus: cpus.to_vec(),
                                followers: Vec::new(),
                                extra_samplers,
                                event_ids,
                                raw_ids,
                                precisions,
                                sideband,
                                gate: Mutex::default(),
                                _lease: lease,
                            });
                        }

                        Err(OpenError::Event { error, .. })
                            if error.raw_os_error() == Some(libc::ESRCH) => {}
                        Err(error) => return Err(error),
                    }

                    continue;
                };

                events.follow(&attr, sideband.as_ref(), &extra_attrs, thread, cpus)?;
            }
        }

        let events = owner
            .ok_or_else(|| OpenError::NoProcess(std::io::Error::from_raw_os_error(libc::ESRCH)))?;
        record!(
            "perf attach to {:?}: {} threads, {} CPUs, {} pages each",
            pids,
            opened.len(),
            cpus.len(),
            events.pages
        );

        Ok(events)
    }

    fn follow(
        &mut self,
        attr: &sys::Attr,
        sideband: Option<&sys::Attr>,
        extra_attrs: &[(u32, sys::Attr)],
        thread: i32,
        cpus: &[u32],
    ) -> Result<(), OpenError> {
        for (ring, &cpu) in self.rings.iter().zip(cpus) {
            for (attr, fds) in [
                (Some(attr), &mut self.followers),
                (sideband, &mut self.sideband),
            ] {
                let Some(attr) = attr else {
                    continue;
                };
                let fd = match sys::open(attr, thread, i32::try_from(cpu).unwrap_or(i32::MAX)) {
                    Ok(fd) => fd,
                    Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return Ok(()),
                    Err(error) => return Err(OpenError::Event { cpu, error }),
                };

                sys::set_output(&fd, ring.fd()).map_err(|error| OpenError::Event { cpu, error })?;
                if (attr.sample_type & sys::sample::RAW) != 0
                    && let Ok(id) = sys::id(&fd)
                {
                    self.raw_ids.push(id);
                }
                fds.push(fd);
            }
            for &(event_index, ref extra_attr) in extra_attrs {
                let fd = match sys::open(extra_attr, thread, i32::try_from(cpu).unwrap_or(i32::MAX))
                {
                    Ok(fd) => fd,
                    Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return Ok(()),
                    Err(error) => return Err(OpenError::Event { cpu, error }),
                };
                sys::set_output(&fd, ring.fd()).map_err(|error| OpenError::Event { cpu, error })?;
                if let Ok(id) = sys::id(&fd) {
                    self.event_ids.push((id, event_index));
                    if (extra_attr.sample_type & sys::sample::RAW) != 0 {
                        self.raw_ids.push(id);
                    }
                }
                self.extra_samplers.push(fd);
            }
        }

        Ok(())
    }

    #[must_use]
    pub fn event_ids(&self) -> &[(u64, u32)] {
        &self.event_ids
    }

    #[must_use]
    pub fn raw_ids(&self) -> &[u64] {
        &self.raw_ids
    }

    #[must_use]
    pub fn precisions(&self) -> &[SamplingPrecision] {
        &self.precisions
    }

    pub const fn pages(&self) -> usize {
        self.pages
    }

    #[cfg(test)]
    pub const fn ring_count(&self) -> usize {
        self.rings.len()
    }

    pub fn run_program(&self, program: std::os::fd::BorrowedFd<'_>) -> std::io::Result<()> {
        for fd in self
            .rings
            .iter()
            .map(sys::Ring::fd)
            .chain(&self.followers)
            .chain(&self.extra_samplers)
        {
            sys::set_bpf(fd, program)?;
        }

        Ok(())
    }

    pub fn outputs(&self) -> Result<Vec<Output>, OpenError> {
        let attr = sys::Attr {
            size: sys::ATTR_SIZE,
            kind: sys::TYPE_SOFTWARE,
            config: sys::COUNT_SW_BPF_OUTPUT,
            sample_period: 1,
            sample_type: OUTPUT_SAMPLE_TYPE,
            flags: sys::flag::USE_CLOCKID,
            clockid: libc::CLOCK_MONOTONIC,
            ..sys::Attr::default()
        };

        self.rings
            .iter()
            .zip(&self.cpus)
            .map(|(ring, &cpu)| {
                let failed = |error| OpenError::Event { cpu, error };
                let fd =
                    sys::open(&attr, -1, i32::try_from(cpu).unwrap_or(i32::MAX)).map_err(failed)?;
                sys::set_output(&fd, ring.fd()).map_err(failed)?;
                let id = sys::id(&fd).map_err(failed)?;

                Ok(Output { cpu, fd, id })
            })
            .collect()
    }

    pub fn drain(&self, out: &mut Vec<u8>) -> usize {
        if self.buffered.is_none() {
            let before = out.len();
            for ring in &self.rings {
                ring.drain(out);
            }
            return out.len() - before;
        }

        let mut blocks = Blocks::default();
        let drained = self.drain_blocks(&mut blocks);
        for block in &blocks.filled {
            out.extend_from_slice(block);
        }
        blocks.emptied.append(&mut blocks.filled);
        if let Some(queue) = &self.buffered {
            queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take_back(&mut blocks.emptied);
        }
        drained
    }

    pub fn drain_blocks(&self, blocks: &mut Blocks) -> usize {
        let (block, ring_bytes) = (self.block_bytes(), self.pages * sys::page_size());
        let Some(queue) = &self.buffered else {
            let mut queue = Queue::default();
            queue.take_back(&mut blocks.emptied);
            for ring in &self.rings {
                queue.drain_ring(ring, ring_bytes, block);
            }
            let drained = queue.hand_on(&mut blocks.filled);
            blocks.emptied.append(&mut queue.free);
            return drained;
        };

        let mut queue = queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue.take_back(&mut blocks.emptied);
        for ring in &self.rings {
            queue.drain_ring(ring, ring_bytes, block);
        }
        queue.hand_on(&mut blocks.filled)
    }

    fn block_bytes(&self) -> usize {
        (4 * self.pages * sys::page_size()).max(BLOCK_BYTES)
    }

    pub fn read_while<R>(&self, work: impl FnOnce() -> R) -> R {
        let Some(queue) = &self.buffered else {
            return work();
        };
        let (block, ring_bytes) = (self.block_bytes(), self.pages * sys::page_size());
        let stop = AtomicBool::new(false);
        let poller = sys::Poller::new(&self.rings).ok();
        let reading = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                reading.wait();
                let began = sys::thread_cpu();
                let sampling: Vec<u64> = if self.pause_on_full {
                    self.rings
                        .iter()
                        .map(sys::Ring::fd)
                        .chain(&self.followers)
                        .chain(&self.extra_samplers)
                        .filter_map(|fd| sys::id(fd).ok())
                        .collect()
                } else {
                    Vec::new()
                };
                let mut drained = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let mut queue = queue
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let pass = Pass::of(
                        queue.bytes,
                        self.queue_bytes,
                        self.pause_on_full,
                        !sampling.is_empty(),
                    );
                    let Pass::Drain {
                        behind: now_behind,
                        shorten,
                    } = pass
                    else {
                        drop(queue);
                        std::thread::sleep(self.reader_wait);
                        continue;
                    };
                    self.fall_behind(now_behind);
                    let before = queue.bytes;
                    if shorten {
                        for ring in &self.rings {
                            drained.clear();
                            ring.drain(&mut drained);
                            let into = queue.room(drained.len(), block);
                            let before = into.len();
                            let shortened = decode::shorten_stacks(
                                &drained,
                                &sampling,
                                &self.raw_ids,
                                SHORT_STACK_BYTES,
                                into,
                            );
                            queue.bytes += into.len() - before;
                            self.shortened.fetch_add(shortened, Ordering::Relaxed);
                        }
                    } else {
                        for ring in &self.rings {
                            queue.drain_ring(ring, ring_bytes, block);
                        }
                    }
                    let grew = queue.bytes > before;
                    drop(queue);
                    if grew {
                        sys::signal(&self.handed);
                    }
                    let elapsed = sys::thread_cpu().saturating_sub(began);
                    self.reader_cpu.store(
                        u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX),
                        Ordering::Relaxed,
                    );
                    match &poller {
                        Some(poller) => poller.wait(&self.rings, READER_TICK),
                        None => {
                            sys::poll(self.rings.iter().map(|ring| ring.fd().as_fd()), READER_TICK);
                        }
                    }
                }
            });
            reading.wait();
            let guard = StopReader(&stop, poller.as_ref());
            let result = work();
            drop(guard);
            let _ = reader.join();
            result
        })
    }

    fn fall_behind(&self, behind: bool) {
        let mut gate = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if gate.holds(Hold::Behind) == behind {
            return;
        }
        if let Some(on) = gate.hold(Hold::Behind, behind, sys::monotonic()) {
            self.enable_sampling(on);
        }
        drop(gate);
        if behind {
            record!("perf: the reader is behind, sampling is off");
        } else {
            record!("perf: the reader caught up");
        }
    }

    pub fn behind(&self, until: Option<u64>) -> Vec<(u64, u64)> {
        self.gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_spans(until)
    }

    pub(crate) const fn set_queue_bytes(&mut self, bytes: usize) {
        self.queue_bytes = if bytes > QUEUE_BYTES {
            QUEUE_BYTES
        } else {
            bytes
        };
    }

    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        self.buffered.as_ref().map_or(0, |queue| {
            queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .bytes
        })
    }

    #[cfg(test)]
    fn is_behind(&self) -> bool {
        self.gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .holds(Hold::Behind)
    }

    #[cfg(test)]
    pub(crate) fn rings_read(&self) -> bool {
        self.rings.iter().all(|ring| ring.unread() == 0)
    }

    #[cfg(test)]
    pub(crate) fn holding_the_reader<R>(&self, work: impl FnOnce() -> R) -> R {
        let held = self.buffered.as_ref().map(|queue| {
            queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        let result = work();
        drop(held);
        result
    }

    pub fn reader_cpu(&self) -> Duration {
        Duration::from_nanos(self.reader_cpu.load(Ordering::Relaxed))
    }

    pub fn untrusted(&self) -> u64 {
        self.rings.iter().map(sys::Ring::untrusted).sum()
    }

    pub fn wait(&self, timeout: Duration, exit: BorrowedFd<'_>) {
        if self.buffered.is_some() {
            sys::poll([self.handed.as_fd(), exit], timeout);
            sys::clear(&self.handed);
        } else {
            sys::poll(
                self.rings
                    .iter()
                    .map(|ring| ring.fd().as_fd())
                    .chain([exit]),
                timeout,
            );
        }
    }

    pub fn counts(&self) -> Counts {
        let sum = |fds: &mut dyn Iterator<Item = &OwnedFd>| {
            fds.filter_map(|fd| sys::counts(fd).ok())
                .fold((0, 0), |(count, lost), (more, also)| {
                    (count + more, lost + also)
                })
        };
        let (counted, lost) = sum(&mut self.rings.iter().map(sys::Ring::fd).chain(&self.followers));
        let (_, extra_lost) = sum(&mut self.extra_samplers.iter());
        let (_, sideband) = sum(&mut self.sideband.iter());
        let (lost_samples, lost_records) = if self.sideband.is_empty() {
            (extra_lost, lost)
        } else {
            (lost + extra_lost, sideband)
        };

        Counts {
            counted,
            lost_samples,
            lost_records,
            untrusted: self.untrusted(),
            shortened: self.shortened.load(Ordering::Relaxed),
        }
    }

    pub fn start(&self) {
        let gate = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        debug_assert!(
            !gate.holds(Hold::Ended),
            "events started after they stopped"
        );
        self.enable_sampling(gate.held == 0);
        drop(gate);
        for fd in &self.sideband {
            let _ = sys::enable(fd, true);
        }
    }

    pub fn stop(&self) {
        let mut gate = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(on) = gate.hold(Hold::Ended, true, sys::monotonic()) {
            self.enable_sampling(on);
        }
        drop(gate);
        for fd in &self.sideband {
            let _ = sys::enable(fd, false);
        }
    }

    pub fn hold(&self, who: Hold, held: bool) {
        debug_assert!(
            matches!(who, Hold::Snapshot | Hold::Budget),
            "{who:?} is held by the events themselves"
        );
        let mut gate = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(on) = gate.hold(who, held, sys::monotonic()) {
            self.enable_sampling(on);
        }
    }

    fn enable_sampling(&self, on: bool) {
        for fd in self
            .rings
            .iter()
            .map(sys::Ring::fd)
            .chain(&self.followers)
            .chain(&self.extra_samplers)
        {
            let _ = sys::enable(fd, on);
        }
    }
}

struct StopReader<'a>(&'a AtomicBool, Option<&'a sys::Poller>);

impl Drop for StopReader<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
        if let Some(poller) = self.1 {
            poller.wake();
        }
    }
}

fn collection_buffer(options: &EventOptions) -> Option<Mutex<Queue>> {
    (!matches!(options.source, Source::Mappings)).then(Mutex::default)
}

const READER_TICK: Duration = Duration::from_millis(100);

fn reader_wait(options: &EventOptions) -> Duration {
    match options.source {
        Source::Clock { period } if period > Duration::from_millis(2) => Duration::from_millis(100),
        _ => Duration::from_micros(100),
    }
}

const fn sideband_flags(switches: bool) -> u64 {
    use sys::flag;
    flag::MMAP
        | flag::MMAP2
        | flag::COMM
        | flag::COMM_EXEC
        | flag::TASK
        | if switches { flag::CONTEXT_SWITCH } else { 0 }
}

const fn inherit_flags(follow_descendants: bool) -> u64 {
    use sys::flag;
    if follow_descendants {
        flag::INHERIT
    } else {
        flag::INHERIT | flag::INHERIT_THREAD
    }
}

fn attr(options: &EventOptions, start: u64, follow_descendants: bool) -> sys::Attr {
    source_attr(options.source, options, start, follow_descendants)
}

fn source_attr(
    source: Source,
    options: &EventOptions,
    start: u64,
    follow_descendants: bool,
) -> sys::Attr {
    use sys::flag;
    let mut attr = sys::Attr {
        size: sys::ATTR_SIZE,
        sample_type: decode::SAMPLE_TYPE,
        flags: start
            | inherit_flags(follow_descendants)
            | if options.kernel {
                0
            } else {
                flag::EXCLUDE_KERNEL
            }
            | flag::EXCLUDE_HV
            | flag::SAMPLE_ID_ALL
            | flag::EXCLUDE_CALLCHAIN_KERNEL
            | flag::USE_CLOCKID
            | flag::WATERMARK,
        read_format: sys::FORMAT_LOST,
        sample_regs_user: decode::REGISTERS,
        sample_stack_user: options.stack_bytes,
        clockid: libc::CLOCK_MONOTONIC,
        sample_max_stack: crate::unwind::sample::CHAIN_LIMIT,
        ..sys::Attr::default()
    };

    if source == Source::Mappings {
        attr.flags |= sideband_flags(options.switches);
    }

    match source {
        Source::Clock { period } => {
            attr.kind = sys::TYPE_SOFTWARE;
            attr.config = sys::COUNT_SW_CPU_CLOCK;
            attr.sample_period = u64::try_from(period.as_nanos()).unwrap_or(u64::MAX).max(1);
        }
        Source::Event {
            kind,
            config,
            period,
            freq,
        } => {
            attr.kind = kind;
            attr.config = config;
            attr.sample_period = period.max(1);
            if freq {
                attr.flags |= flag::FREQ;
            }
        }
        Source::Breakpoint { address, period } => {
            attr.kind = sys::TYPE_BREAKPOINT;
            if period > 1 {
                attr.sample_type &= !sys::sample::PERIOD;
            }
            attr.bp_type = sys::BREAKPOINT_EXECUTE;
            attr.bp_addr = address;
            attr.bp_len = 8;
            attr.sample_period = period.max(1);
        }
        Source::Mappings => {
            attr.kind = sys::TYPE_SOFTWARE;
            attr.config = sys::COUNT_SW_DUMMY;
        }
    }

    attr
}

fn sideband_attr(
    options: &EventOptions,
    start: u64,
    follow_descendants: bool,
) -> Option<sys::Attr> {
    use sys::flag;
    (options.source != Source::Mappings).then(|| sys::Attr {
        size: sys::ATTR_SIZE,
        kind: sys::TYPE_SOFTWARE,
        config: sys::COUNT_SW_DUMMY,
        sample_type: decode::SAMPLE_ID_TYPE,
        flags: start
            | inherit_flags(follow_descendants)
            | flag::EXCLUDE_HV
            | flag::SAMPLE_ID_ALL
            | flag::USE_CLOCKID
            | sideband_flags(options.switches),
        read_format: sys::FORMAT_LOST,
        clockid: libc::CLOCK_MONOTONIC,
        ..sys::Attr::default()
    })
}

fn into_rings(
    attr: &sys::Attr,
    pid: i32,
    cpus: &[u32],
    rings: &[sys::Ring],
) -> Result<Vec<OwnedFd>, OpenError> {
    let events = open_each(attr, pid, cpus)?;
    for ((fd, ring), &cpu) in events.iter().zip(rings).zip(cpus) {
        sys::set_output(fd, ring.fd()).map_err(|error| OpenError::Event { cpu, error })?;
    }

    Ok(events)
}

fn has_cap_ipc_lock() -> bool {
    const CAP_IPC_LOCK_BIT: u32 = 14;
    std::fs::read("/proc/self/status")
        .ok()
        .and_then(|status| super::proc_status::hex_field(&status, b"CapEff:"))
        .is_some_and(|eff| eff & (1_u64 << CAP_IPC_LOCK_BIT) != 0)
}

/// Largest power-of-two per-CPU ring page count expected to fit within the
/// unprivileged `perf_event_mlock_kb` + `RLIMIT_MEMLOCK` budget, avoiding
/// repeated `EPERM` open/mmap retry loops on high-core-count machines.
fn mlock_budget_pages(cpus: usize) -> Option<usize> {
    if cpus == 0 || nix::unistd::geteuid().is_root() || has_cap_ipc_lock() {
        return None;
    }
    let (soft, _) =
        nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_MEMLOCK).ok()?;
    if soft == nix::sys::resource::RLIM_INFINITY {
        return None;
    }
    let kib: usize = std::fs::read_to_string("/proc/sys/kernel/perf_event_mlock_kb")
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let online = online_cpus().ok()?.len().max(cpus);
    let page = sys::page_size();
    let total_bytes = kib
        .saturating_mul(1024)
        .saturating_mul(online)
        .saturating_add(usize::try_from(soft).unwrap_or(usize::MAX));
    let per_cpu_pages = total_bytes / page / cpus;
    let data_pages = per_cpu_pages.saturating_sub(1);
    if data_pages == 0 {
        return Some(1);
    }
    Some(1_usize << (usize::BITS - 1 - data_pages.leading_zeros()))
}

struct Leased {
    pages: usize,
    lease: lease::Lease,
}

impl Leased {
    /// Leases `pages` per CPU for `cpus` CPUs, and the fewest pages for `spare` more.
    fn take(options: &EventOptions, cpus: usize, spare: usize) -> Self {
        let fewest = min_pages(options.stack_bytes);
        let requested = options.ring_pages.next_power_of_two().max(fewest);
        let mut pages =
            mlock_budget_pages(cpus).map_or(requested, |cap| requested.min(cap).max(fewest));
        let floor = match options.source {
            Source::Mappings => fewest,
            _ => (64 / cpus.max(1)).max(fewest).min(pages),
        };

        loop {
            let bytes = ((pages + 1) * cpus + (fewest + 1) * spare) * sys::page_size();
            if let Some(lease) = lease::own(bytes) {
                return Self { pages, lease };
            }

            let wanted = match options.source {
                _ if pages > floor => lease::Wanted::Try,
                Source::Mappings => lease::Wanted::Beside,
                _ => lease::Wanted::Wait,
            };
            match lease::take(bytes, wanted) {
                Some(lease) => return Self { pages, lease },
                None => pages = (pages / 2).max(floor),
            }
        }
    }
}

struct OpenedRings {
    attr: sys::Attr,
    precision: SamplingPrecision,
    rings: Vec<sys::Ring>,
    pages: usize,
    watermark: u32,
    lease: lease::Lease,
}

fn open_rings_with_precision(
    base_attr: sys::Attr,
    pid: i32,
    cpus: &[u32],
    full: usize,
    options: &EventOptions,
    leased: Leased,
) -> Result<OpenedRings, OpenError> {
    assert!(
        full >= 1 && full <= cpus.len(),
        "{full} of {} CPUs",
        cpus.len()
    );
    let candidates = precision::probe_candidates(base_attr, pid, cpus.first().copied());
    let mut leased = Some(leased);
    let last_index = candidates.len().saturating_sub(1);
    for (idx, (candidate, prec)) in candidates.into_iter().enumerate() {
        let Some(current_lease) = leased.take() else {
            break;
        };
        let Leased { mut pages, lease } = current_lease;
        let fewest = min_pages(options.stack_bytes);
        let mut attr = candidate;
        attr.wakeup_watermark = watermark(pages);
        let fds = match open_tiered(&attr, pid, cpus, full, fewest) {
            Ok(fds) => fds,
            Err(OpenError::Event { error, .. })
                if idx < last_index && precision::is_fallback_error(&error) =>
            {
                leased = Some(Leased { pages, lease });
                continue;
            }
            Err(error) => return Err(error),
        };
        let mut current_fds = Some(fds);
        loop {
            attr.wakeup_watermark = watermark(pages);
            let fds = match current_fds.take() {
                Some(fds) => fds,
                None => open_tiered(&attr, pid, cpus, full, fewest)?,
            };
            let mapped: std::io::Result<Vec<sys::Ring>> = fds
                .into_iter()
                .enumerate()
                .map(|(at, fd)| sys::Ring::map(fd, if at < full { pages } else { fewest }))
                .collect();
            match mapped {
                Ok(rings) => {
                    return Ok(OpenedRings {
                        attr,
                        precision: prec,
                        rings,
                        pages,
                        watermark: attr.wakeup_watermark,
                        lease,
                    });
                }
                Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
                    if pages == fewest {
                        return Err(OpenError::RingBudget { pages });
                    }
                    pages /= 2;
                }
                Err(error) => return Err(OpenError::Ring(error)),
            }
        }
    }
    Err(OpenError::Event {
        cpu: cpus.first().copied().unwrap_or(0),
        error: std::io::Error::from_raw_os_error(libc::EOPNOTSUPP),
    })
}

fn into_rings_with_precision(
    base_attr: sys::Attr,
    pid: i32,
    cpus: &[u32],
    rings: &[sys::Ring],
) -> Result<(sys::Attr, SamplingPrecision, Vec<OwnedFd>), OpenError> {
    let candidates = precision::probe_candidates(base_attr, pid, cpus.first().copied());
    let last_index = candidates.len().saturating_sub(1);
    for (idx, (candidate, prec)) in candidates.into_iter().enumerate() {
        match into_rings(&candidate, pid, cpus, rings) {
            Ok(fds) => return Ok((candidate, prec, fds)),
            Err(OpenError::Event { error, .. })
                if idx < last_index && precision::is_fallback_error(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Err(OpenError::Event {
        cpu: cpus.first().copied().unwrap_or(0),
        error: std::io::Error::from_raw_os_error(libc::EOPNOTSUPP),
    })
}

/// Probes whether hardware `cycles` sampling (IBS / PEBS / imprecise PMU) can
/// be opened by this process on `first_cpu` (or the first allowed CPU).
pub fn probe_hardware_cycles(
    kernel: bool,
    first_cpu: Option<u32>,
) -> std::io::Result<SamplingPrecision> {
    let cpu = first_cpu
        .or_else(|| {
            affinity_cpus(std::process::id())
                .ok()
                .and_then(|cpus| cpus.first().copied())
        })
        .and_then(|c| i32::try_from(c).ok())
        .unwrap_or(-1);
    let probe_options = EventOptions {
        source: Source::Event {
            kind: sys::TYPE_HARDWARE,
            config: sys::COUNT_HW_CPU_CYCLES,
            period: 999,
            freq: true,
        },
        extra_sources: Vec::new(),
        stack_bytes: 512,
        kernel,
        ring_pages: 4,
        switches: false,
    };
    let base_attr = attr(&probe_options, sys::flag::DISABLED, false);
    precision::probe_hardware_cycles_with(base_attr, precision::detect_ibs_op(), |candidate| {
        sys::open(candidate, 0, cpu).map(|_| ())
    })
}

fn threads(pid: u32) -> std::io::Result<Vec<u32>> {
    let mut threads = Vec::new();
    for entry in std::fs::read_dir(format!("/proc/{pid}/task"))? {
        if let Some(tid) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        {
            threads.push(tid);
        }
    }

    threads.sort_unstable();
    Ok(threads)
}

pub fn descendants(pid: u32) -> Vec<u32> {
    descendants_except(pid, &std::collections::BTreeSet::new())
}

pub fn descendants_except(pid: u32, skip: &std::collections::BTreeSet<u32>) -> Vec<u32> {
    let mut children: std::collections::BTreeMap<u32, Vec<u32>> = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(process) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{process}/stat")) else {
            continue;
        };
        let parent = stat
            .rfind(')')
            .and_then(|end| stat[end + 1..].split_whitespace().nth(1)?.parse().ok());
        if let Some(parent) = parent {
            children.entry(parent).or_default().push(process);
        }
    }

    let mut tree = vec![pid];
    let mut next = 0;
    while let Some(&process) = tree.get(next) {
        for child in children.remove(&process).unwrap_or_default() {
            if !skip.contains(&child) {
                tree.push(child);
            }
        }
        next += 1;
    }
    tree.remove(0);
    tree
}

fn raise_descriptor_limit() {
    use nix::sys::resource::{Resource, getrlimit, setrlimit};
    if let Ok((_, hard)) = getrlimit(Resource::RLIMIT_NOFILE) {
        let _ = setrlimit(Resource::RLIMIT_NOFILE, hard, hard);
    }
}

fn watermark(pages: usize) -> u32 {
    u32::try_from(pages * sys::page_size() / 4).unwrap_or(u32::MAX)
}

/// Opens the first `full` of `cpus` with `attr`, and the rest to wake at `fewest` pages' watermark.
fn open_tiered(
    attr: &sys::Attr,
    pid: i32,
    cpus: &[u32],
    full: usize,
    fewest: usize,
) -> Result<Vec<OwnedFd>, OpenError> {
    let (wide, spare) = cpus.split_at(full);
    let mut fds = open_each(attr, pid, wide)?;
    if !spare.is_empty() {
        let mut small = *attr;
        small.wakeup_watermark = watermark(fewest);
        fds.extend(open_each(&small, pid, spare)?);
    }
    Ok(fds)
}

fn open_each(attr: &sys::Attr, pid: i32, cpus: &[u32]) -> Result<Vec<OwnedFd>, OpenError> {
    cpus.iter()
        .map(|&cpu| {
            sys::open(attr, pid, i32::try_from(cpu).unwrap_or(i32::MAX)).map_err(
                |error| match error.raw_os_error() {
                    Some(libc::EACCES | libc::EPERM) => OpenError::Denied {
                        paranoid: std::fs::read_to_string("/proc/sys/kernel/perf_event_paranoid")
                            .map_or_else(|_| "unknown".into(), |text| text.trim().to_owned()),
                        error,
                    },
                    Some(libc::ENOENT | libc::EOPNOTSUPP | libc::ENODEV)
                        if attr.kind == sys::TYPE_HARDWARE =>
                    {
                        OpenError::HardwareUnavailable { error }
                    }
                    _ => OpenError::Event { cpu, error },
                },
            )
        })
        .collect()
}

/// A non-empty, sorted, deduplicated list of Linux CPU indices within `CpuSet` capacity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuList(Vec<u32>);

impl CpuList {
    #[must_use]
    pub fn as_slice(&self) -> &[u32] {
        &self.0
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("CPU list must not be empty (expected e.g. 0, 2, or 0-3)".to_owned());
        }

        let max_cpu = u32::try_from(nix::sched::CpuSet::count()).unwrap_or(u32::MAX);
        let mut cpus = std::collections::BTreeSet::new();
        for part in trimmed.split(',') {
            let part = part.trim();
            if part.is_empty() {
                return Err(format!("empty entry in CPU list '{text}'"));
            }

            if let Some((first, last)) = part.split_once('-') {
                let start = first
                    .trim()
                    .parse::<u32>()
                    .map_err(|_| format!("invalid CPU '{part}' in '{text}'"))?;
                let end = last
                    .trim()
                    .parse::<u32>()
                    .map_err(|_| format!("invalid CPU '{part}' in '{text}'"))?;
                if start > end {
                    return Err(format!("reversed CPU range '{part}' in '{text}'"));
                }
                if end >= max_cpu {
                    return Err(format!(
                        "CPU {end} in '{part}' exceeds CpuSet capacity ({max_cpu})"
                    ));
                }
                for cpu in start..=end {
                    cpus.insert(cpu);
                }
            } else {
                let cpu = part
                    .parse::<u32>()
                    .map_err(|_| format!("invalid CPU '{part}' in '{text}'"))?;
                if cpu >= max_cpu {
                    return Err(format!("CPU {cpu} exceeds CpuSet capacity ({max_cpu})"));
                }
                cpus.insert(cpu);
            }
        }

        Ok(Self(cpus.into_iter().collect()))
    }
}

impl std::str::FromStr for CpuList {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl std::fmt::Display for CpuList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&format_cpu_slice(&self.0))
    }
}

fn format_cpu_slice(cpus: &[u32]) -> String {
    let mut parts = Vec::new();
    let mut i = 0;
    while let Some(&start) = cpus.get(i) {
        let mut end = start;
        while cpus
            .get(i + 1)
            .is_some_and(|&next| end.checked_add(1) == Some(next))
        {
            i += 1;
            end += 1;
        }
        if start == end {
            parts.push(start.to_string());
        } else {
            parts.push(format!("{start}-{end}"));
        }
        i += 1;
    }
    parts.join(",")
}

fn validate_cpus(requested: &CpuList) -> Result<(), OpenError> {
    let online = online_cpus().map_err(OpenError::Cpus)?;
    for &cpu in requested.as_slice() {
        if !online.contains(&cpu) {
            return Err(OpenError::CpuRequest(format!(
                "CPU {cpu} is not online (online: {})",
                format_cpu_slice(&online)
            )));
        }
    }
    Ok(())
}

fn pin_pid_to_cpus(pid: u32, cpus: &CpuList) -> Result<(), OpenError> {
    let mut set = nix::sched::CpuSet::new();
    for &cpu in cpus.as_slice() {
        let index = usize::try_from(cpu)
            .map_err(|_| OpenError::CpuRequest(format!("CPU {cpu} out of range")))?;
        set.set(index).map_err(|err| OpenError::Pin {
            cpus: cpus.to_string(),
            error: std::io::Error::from(err),
        })?;
    }
    let raw = i32::try_from(pid).map_err(|_| OpenError::Pin {
        cpus: cpus.to_string(),
        error: std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid pid {pid}"),
        ),
    })?;
    let target = nix::unistd::Pid::from_raw(raw);
    nix::sched::sched_setaffinity(target, &set).map_err(|err| {
        let error = if err == nix::errno::Errno::EINVAL {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid CPU mask (check cgroup cpuset restrictions)",
            )
        } else {
            std::io::Error::from(err)
        };
        OpenError::Pin {
            cpus: cpus.to_string(),
            error,
        }
    })?;

    // Verify the kernel did not silently narrow the mask (e.g. via cgroup cpuset).
    if let Ok(actual) = nix::sched::sched_getaffinity(target) {
        let missing: Vec<u32> = cpus
            .as_slice()
            .iter()
            .copied()
            .filter(|&cpu| !usize::try_from(cpu).is_ok_and(|i| actual.is_set(i).unwrap_or(false)))
            .collect();
        if !missing.is_empty() {
            return Err(OpenError::Pin {
                cpus: cpus.to_string(),
                error: std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "kernel narrowed affinity (CPUs {} excluded, likely by cgroup cpuset)",
                        format_cpu_slice(&missing)
                    ),
                ),
            });
        }
    }

    Ok(())
}

pub fn online_cpus() -> std::io::Result<Vec<u32>> {
    let text = std::fs::read_to_string("/sys/devices/system/cpu/online")?;
    let mut cpus = Vec::new();

    for part in text.trim().split(',').filter(|part| !part.is_empty()) {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        let parse = |text: &str| {
            text.parse::<u32>()
                .map_err(|_| std::io::Error::other(format!("CPU list '{}'", text.trim())))
        };

        cpus.extend(parse(first)?..=parse(last)?);
    }

    Ok(cpus)
}

/// Online CPUs allowed by `pid`'s CPU affinity mask (`pid == 0` queries the current thread).
pub fn affinity_cpus(pid: u32) -> std::io::Result<Vec<u32>> {
    let online = online_cpus()?;
    let target = nix::unistd::Pid::from_raw(i32::try_from(pid).unwrap_or(0));
    let Ok(allowed) = nix::sched::sched_getaffinity(target) else {
        return Ok(online);
    };
    let filtered: Vec<u32> = online
        .iter()
        .copied()
        .filter(|&cpu| usize::try_from(cpu).is_ok_and(|cpu| allowed.is_set(cpu).unwrap_or(false)))
        .collect();
    if filtered.is_empty() {
        Ok(online)
    } else {
        Ok(filtered)
    }
}

fn affinity_cpus_many(pids: &[u32]) -> std::io::Result<Vec<u32>> {
    let online = online_cpus()?;
    let mut union = std::collections::BTreeSet::new();
    for &pid in pids {
        let target = nix::unistd::Pid::from_raw(i32::try_from(pid).unwrap_or(0));
        let Ok(allowed) = nix::sched::sched_getaffinity(target) else {
            return Ok(online);
        };
        for &cpu in &online {
            if usize::try_from(cpu).is_ok_and(|cpu| allowed.is_set(cpu).unwrap_or(false)) {
                union.insert(cpu);
            }
        }
    }
    if union.is_empty() {
        Ok(online)
    } else {
        Ok(union.into_iter().collect())
    }
}

#[derive(Debug)]
pub struct Attached {
    pub events: Events,
    pub process: ProcessWatch,
}

#[derive(Debug)]
pub struct ProcessWatch(OwnedFd);

impl AsFd for ProcessWatch {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

pub fn attach(
    pid: u32,
    options: &EventOptions,
    budget: usize,
    held: bool,
) -> Result<Attached, OpenError> {
    let process = super::native::pidfd_open(nix::unistd::Pid::from_raw(
        i32::try_from(pid).unwrap_or(i32::MAX),
    ))
    .map_err(|error| OpenError::NoProcess(error.into()))?;
    let events = if held {
        Events::attach_held(pid, options, budget)?
    } else {
        Events::attach(pid, options, budget)?
    };

    Ok(Attached {
        events,
        process: ProcessWatch(process),
    })
}

#[derive(Debug)]
pub struct AttachedMany {
    pub events: Events,
    pub wake: ProcessWatch,
}

pub fn attach_many(
    pids: &[u32],
    inherit: bool,
    options: &EventOptions,
    budget: usize,
    held: bool,
) -> Result<AttachedMany, OpenError> {
    if pids.is_empty() {
        return Err(OpenError::NoProcess(std::io::Error::from_raw_os_error(
            libc::ESRCH,
        )));
    }
    let wake = sys::handoff().map_err(OpenError::Handoff)?;
    let events = if held {
        Events::attach_many_held(pids, inherit, options, budget)?
    } else {
        Events::attach_many(pids, inherit, options, budget)?
    };
    Ok(AttachedMany {
        events,
        wake: ProcessWatch(wake),
    })
}

pub fn program_bias(pid: u32) -> Option<crate::LoadBias> {
    use std::os::unix::fs::MetadataExt;
    let inode = std::fs::metadata(format!("/proc/{pid}/exe")).ok()?.ino();
    let mapped = mappings(pid)
        .ok()?
        .into_iter()
        .find(|mapped| mapped.inode == inode)?;

    identify(&decode::Mmap {
        pid: crate::model::Pid::new(pid),
        start: mapped.start,
        length: mapped.end - mapped.start,
        file_offset: mapped.file_offset,
        inode: Some(mapped.inode),
        executable: true,
        path: &mapped.path,
        time: 0,
    })
    .map(|(_, bias)| bias)
}

#[derive(Debug)]
pub struct Launched {
    pub pid: u32,
    pub events: Events,

    pub exit: JoinHandle<std::io::Result<ExitStatus>>,

    pub killer: Killer,

    pub executed: std::sync::mpsc::Receiver<()>,

    pub gate: LaunchGate,
}

#[derive(Debug)]
pub struct LaunchGate {
    #[cfg_attr(not(debug_assertions), expect(dead_code))]
    pid: u32,
    go: OwnedFd,
}

impl LaunchGate {
    pub fn open(self) -> std::io::Result<()> {
        let opened = write_all(&self.go, &[1]);
        match &opened {
            Ok(()) => record!("perf launch: {} opened its gate", self.pid),
            #[cfg_attr(not(debug_assertions), expect(unused_variables))]
            Err(error) => record!("perf launch: {}'s gate did not open: {error}", self.pid),
        }

        opened
    }
}

#[derive(Debug)]
pub struct Killer(OwnedFd);

impl Killer {
    pub fn kill(&self) {
        let _ = super::native::pidfd_send_signal(&self.0, super::signals::Signal::SIGKILL);
    }
}

impl AsFd for Killer {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchOptions {
    pub no_address_randomization: bool,

    pub filter: Option<Vec<super::syscalls::seccomp::Instruction>>,

    pub cpus: Option<CpuList>,
}

pub fn launch(
    mut command: Command,
    options: &EventOptions,
    launch: &LaunchOptions,
    held: impl FnOnce(u32, &Events) -> Result<(), String>,
) -> Result<Launched, LaunchError> {
    if let Some(requested) = &launch.cpus {
        validate_cpus(requested).map_err(LaunchError::Events)?;
    }
    // Keep rings across all CPUs available to microscope so a target that widens
    // its own affinity later (e.g. a runtime or nested taskset) never silently
    // loses samples. Only the CPUs it is pinned to get full rings: the rest
    // fit in the mlock budget, and what they drop is counted.
    let mut cpus = affinity_cpus(0).map_err(|error| LaunchError::Events(OpenError::Cpus(error)))?;
    let pinned = launch.cpus.as_ref().map_or(0, |pinned| {
        cpus.sort_by_key(|cpu| !pinned.as_slice().contains(cpu));
        cpus.iter()
            .take_while(|cpu| pinned.as_slice().contains(cpu))
            .count()
    });
    let full = if pinned == 0 { cpus.len() } else { pinned };
    let leased = Leased::take(options, full, cpus.len() - full);
    let (pid_read, pid_write) = pipe()?;
    let (go_read, go_write) = pipe()?;
    gate(&mut command, [&pid_write, &go_read, &go_write], launch);
    let (executing, executed) = std::sync::mpsc::channel();
    let spawner = std::thread::Builder::new()
        .name("microscope-record-child".into())
        .spawn(move || {
            let spawned = command.spawn();

            drop((pid_write, go_read));
            let child = spawned?;
            let _ = executing.send(());

            let exit = super::native::pidfd_open(nix::unistd::Pid::from_raw(
                i32::try_from(child.id()).unwrap_or(i32::MAX),
            ));
            if let Ok(exit) = &exit {
                sys::wait_readable(exit);
            }

            super::reaped::REAPED.wait_unheld(child.id());
            reap(child)
        })
        .map_err(LaunchError::Spawn)?;

    let mut pid = [0_u8; 4];
    if read_exact(&pid_read, &mut pid).is_err() {
        let error = match spawner.join() {
            Ok(Err(error)) => error,
            _ => std::io::Error::other("the program did not start"),
        };

        return Err(LaunchError::Spawn(error));
    }

    let pid = u32::from_le_bytes(pid);
    record!("perf launch: {pid} waits at its gate");

    super::reaped::REAPED.watch(pid);

    if let Some(requested) = &launch.cpus
        && let Err(error) = pin_pid_to_cpus(pid, requested)
    {
        record!("perf launch: pinning {pid} failed: {error}");
        drop(go_write);
        let _ = spawner.join();
        return Err(LaunchError::Events(error));
    }

    let killer = match super::native::pidfd_open(nix::unistd::Pid::from_raw(
        i32::try_from(pid).unwrap_or(i32::MAX),
    )) {
        Ok(descriptor) => Killer(descriptor),
        Err(error) => {
            drop(go_write);
            let _ = spawner.join();
            return Err(LaunchError::Spawn(error.into()));
        }
    };

    let events = match Events::open_leased(pid, options, leased, cpus, full) {
        Ok(events) => events,
        Err(error) => {
            record!("perf launch: closing {pid}'s gate unopened: {error}");

            drop(go_write);
            let _ = spawner.join();
            return Err(LaunchError::Events(error));
        }
    };

    if let Err(why) = held(pid, &events) {
        record!("perf launch: closing {pid}'s gate unopened: {why}");
        drop(go_write);
        let _ = spawner.join();
        return Err(LaunchError::Held(why));
    }

    Ok(Launched {
        pid,
        events,
        exit: spawner,
        killer,
        executed,
        gate: LaunchGate { pid, go: go_write },
    })
}

const REAPED_PATIENCE: Duration = Duration::from_secs(5);

fn reap(mut child: std::process::Child) -> std::io::Result<std::process::ExitStatus> {
    use std::os::unix::process::ExitStatusExt as _;
    let pid = child.id();
    match child.wait() {
        Err(error) if error.raw_os_error() == Some(libc::ECHILD) => super::reaped::REAPED
            .take(pid, REAPED_PATIENCE)
            .map(std::process::ExitStatus::from_raw)
            .ok_or_else(|| {
                std::io::Error::other(format!(
                    "program {pid} was reaped by a wait that left no status: {error}"
                ))
            }),
        waited => {
            super::reaped::REAPED.forget(pid);
            waited
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error("starting the program failed: {0}")]
    Spawn(#[from] std::io::Error),

    #[error(transparent)]
    Events(OpenError),

    #[error("{0}")]
    Held(String),
}

fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).map_err(std::io::Error::from)
}

fn read_exact(fd: &OwnedFd, buffer: &mut [u8]) -> std::io::Result<()> {
    let mut file = std::fs::File::from(fd.try_clone()?);
    std::io::Read::read_exact(&mut file, buffer)
}

fn write_all(fd: &OwnedFd, buffer: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::File::from(fd.try_clone()?);
    std::io::Write::write_all(&mut file, buffer)
}

fn gate(
    command: &mut Command,
    [pid_write, go_read, go_write]: [&OwnedFd; 3],
    launch: &LaunchOptions,
) {
    let filter = launch
        .filter
        .as_ref()
        .map(|program| program.iter().copied().map(Into::into).collect());
    super::sys::before_exec(
        command,
        super::sys::BeforeExec {
            dies_with_parent: true,
            fixed_addresses: launch.no_address_randomization,
            gate: Some(super::sys::Gate {
                pid: pid_write.as_raw_fd(),
                go_read: go_read.as_raw_fd(),
                go_write: go_write.as_raw_fd(),
            }),
            filter,
            ..Default::default()
        },
    );
}

pub fn own_vdso() -> Option<(Vec<u8>, u64)> {
    let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
    let range = super::vdso::vdso_mapping(&maps)?;
    let memory = std::fs::File::open("/proc/self/mem").ok()?;
    let image = super::vdso::read_memory_image(range.start, range.end, |address, buffer| {
        std::os::unix::fs::FileExt::read_exact_at(&memory, buffer, address).is_ok()
    })
    .ok()?;

    let link = image
        .load_bias
        .wrapping_unload(crate::VirtualAddress::new(range.start));
    Some((image.data, link.get()))
}

pub fn is_vdso(mmap: &decode::Mmap<'_>) -> bool {
    mmap.executable && mmap.path == super::vdso::VDSO_NAME.as_bytes()
}

pub fn identify(mmap: &decode::Mmap<'_>) -> Option<(PathBuf, crate::LoadBias)> {
    use std::os::unix::ffi::OsStrExt;
    if !mmap.executable || !mmap.path.starts_with(b"/") || jit::is_anonymous_code(mmap) {
        return None;
    }

    let deleted = mmap.path.strip_suffix(b" (deleted)");
    let path = std::path::Path::new(std::ffi::OsStr::from_bytes(deleted.unwrap_or(mmap.path)));
    let pid = mmap.pid;
    let mut candidates = Vec::with_capacity(4);
    if deleted.is_none() {
        candidates.push(path.to_owned());
        let relative = path.strip_prefix("/").unwrap_or(path);
        candidates.push(PathBuf::from(format!("/proc/{pid}/root")).join(relative));
    }

    let end = mmap.start.saturating_add(mmap.length);
    candidates.push(PathBuf::from(format!(
        "/proc/{pid}/map_files/{:x}-{end:x}",
        mmap.start
    )));
    candidates.push(PathBuf::from(format!("/proc/{pid}/exe")));
    let inode = mmap.inode?;

    candidates.into_iter().find_map(|candidate| {
        identify_mapped_module(&ModuleMapping {
            path: candidate,
            inode,
            start: mmap.start,
            file_offset: mmap.file_offset,
            deleted: false,
            executable: true,
        })
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapped {
    pub start: u64,
    pub end: u64,
    pub file_offset: u64,
    pub inode: u64,
    pub executable: bool,

    pub writable: bool,
    pub path: Vec<u8>,
}

fn read_maps_bytes_in(proc_pid: &std::path::Path) -> std::io::Result<Vec<u8>> {
    let maps = std::fs::read(proc_pid.join("maps"))?;
    if !maps.is_empty() {
        return Ok(maps);
    }

    let Ok(threads) = std::fs::read_dir(proc_pid.join("task")) else {
        return Ok(maps);
    };

    Ok(threads
        .filter_map(|thread| std::fs::read(thread.ok()?.path().join("maps")).ok())
        .find(|maps| !maps.is_empty())
        .unwrap_or(maps))
}

pub fn mappings(pid: u32) -> std::io::Result<Vec<Mapped>> {
    let maps = read_maps_bytes_in(std::path::Path::new(&format!("/proc/{pid}")))?;
    let mut mappings = Vec::new();

    for line in maps.split(|byte| *byte == b'\n') {
        let mut fields = line.splitn(6, |byte| *byte == b' ');
        let (Some(range), Some(permissions), Some(offset), Some(_device), Some(inode)) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            continue;
        };

        let path = fields.next().unwrap_or_default().trim_ascii_start();
        let hex = |text: &[u8]| u64::from_str_radix(std::str::from_utf8(text).ok()?, 16).ok();
        let mut bounds = range.splitn(2, |byte| *byte == b'-');
        let (Some(start), Some(end), Some(file_offset)) = (
            bounds.next().and_then(hex),
            bounds.next().and_then(hex),
            hex(offset),
        ) else {
            continue;
        };

        let executable = permissions.get(2) == Some(&b'x');
        let inode = std::str::from_utf8(inode)
            .ok()
            .and_then(|inode| inode.parse().ok());

        let path = if path.is_empty() { b"//anon" } else { path };
        if executable {
            mappings.push(Mapped {
                start,
                end,
                file_offset,
                inode: inode.unwrap_or(0),
                executable,
                writable: permissions.get(1) == Some(&b'w'),
                path: path.to_vec(),
            });
        }
    }

    Ok(mappings)
}

pub fn mapping_at(pid: u32, address: u64) -> std::io::Result<Option<Mapped>> {
    Ok(mappings_at(pid, &[address])?.pop())
}

/// The executable mappings that hold any of `addresses`, each once. Kernels
/// before 6.11 lack `PROCMAP_QUERY`, so there it reads the maps once for all.
pub fn mappings_at(pid: u32, addresses: &[u64]) -> std::io::Result<Vec<Mapped>> {
    let maps = std::fs::File::open(format!("/proc/{pid}/maps"))?;
    let mut listed: Option<Vec<Mapped>> = None;
    let mut found: Vec<Mapped> = Vec::new();

    for &address in addresses {
        let holds = |mapped: &Mapped| (mapped.start..mapped.end).contains(&address);
        if found.iter().any(holds) {
            continue;
        }

        if listed.is_none() {
            match sys::executable_vma(&maps, address) {
                Ok(vma) => {
                    found.extend(vma.map(|vma| Mapped {
                        start: vma.start,
                        end: vma.end,
                        file_offset: vma.offset,
                        inode: vma.inode,
                        executable: true,
                        writable: vma.writable,
                        path: if vma.name.is_empty() {
                            b"//anon".to_vec()
                        } else {
                            vma.name
                        },
                    }));
                    continue;
                }
                Err(error) if error.raw_os_error() == Some(nix::libc::ENOTTY) => {
                    listed = Some(mappings(pid)?);
                }
                Err(error) => return Err(error),
            }
        }

        let all = listed.as_deref().unwrap_or_default();
        let after = all.partition_point(|mapped| mapped.start <= address);
        found.extend(
            after
                .checked_sub(1)
                .and_then(|index| all.get(index))
                .filter(|mapped| holds(mapped))
                .cloned(),
        );
    }

    Ok(found)
}

pub fn is_anonymous(mapping: &Mapped) -> bool {
    mapping.inode == 0 && (mapping.path == b"//anon" || mapping.path.starts_with(b"[anon:"))
}

pub fn copy_of<K: Copy>(
    pid: u32,
    range: &std::ops::Range<u64>,
    sources: &[crate::unwind::code_copies::Source<'_, K>],
) -> Option<crate::unwind::code_copies::Proven<K, ()>> {
    use crate::unwind::code_copies::{PROBE, compare_bytes, prove};

    const CHUNK: usize = 256 * 1024;

    let mut read = |address: u64, length: usize| {
        let mut bytes = vec![0; length];
        let read = read_memory(pid, address, &mut bytes).ok()?;
        bytes.truncate(read);
        Some(bytes)
    };
    let mut probe = |address| {
        let mut bytes = [0; PROBE];
        (read_memory(pid, address, &mut bytes).ok()? == PROBE).then_some(bytes)
    };
    let mut compare =
        |source, copy, limit| (compare_bytes(&mut read, source, copy, limit, CHUNK), ());
    prove(range, sources, &mut probe, &mut compare)
}

pub fn stored_code(
    pid: u32,
    info: &crate::debug_info::DebugInfo,
    loaded: crate::LoadedModule,
    mapped: std::ops::Range<u64>,
) -> Vec<(crate::ImageAddress, crate::ImageAddress)> {
    stored_code_of(&code_keepers(info), pid, loaded, mapped)
}

pub fn code_keepers(
    info: &crate::debug_info::DebugInfo,
) -> Vec<std::sync::Arc<dyn crate::runtime_model::RuntimeModel>> {
    use crate::runtime_model::RuntimeImage;

    let image: std::sync::Arc<dyn RuntimeImage + Send + Sync> =
        std::sync::Arc::clone(&info.image) as _;
    if image.v8().is_none() {
        return Vec::new();
    }
    crate::runtime_model::detect(&image)
        .into_iter()
        .flatten()
        .collect()
}

pub fn stored_code_of(
    keepers: &[std::sync::Arc<dyn crate::runtime_model::RuntimeModel>],
    pid: u32,
    loaded: crate::LoadedModule,
    mapped: std::ops::Range<u64>,
) -> Vec<(crate::ImageAddress, crate::ImageAddress)> {
    if keepers.is_empty() {
        return Vec::new();
    }
    let stop = crate::profiler::LiveStop::memory(pid, loaded.load_bias);
    keepers
        .iter()
        .flat_map(|model| model.process_code(&stop))
        .filter(|range| mapped.start <= range.start.get() && range.end.get() <= mapped.end)
        .map(|range| {
            (
                loaded.load_bias.wrapping_unload(range.start),
                loaded.load_bias.wrapping_unload(range.end),
            )
        })
        .collect()
}

pub fn read_memory(pid: u32, address: u64, buffer: &mut [u8]) -> std::io::Result<usize> {
    let remote = [nix::sys::uio::RemoteIoVec {
        base: usize::try_from(address).map_err(std::io::Error::other)?,
        len: buffer.len(),
    }];
    let mut local = [std::io::IoSliceMut::new(buffer)];
    nix::sys::uio::process_vm_readv(
        nix::unistd::Pid::from_raw(pid.cast_signed()),
        &mut local,
        &remote,
    )
    .map_err(std::io::Error::from)
}

pub fn read_memory_each(pid: u32, reads: &mut [(crate::VirtualAddress, &mut [u8])]) -> Vec<bool> {
    const MOST: usize = 1024;
    let mut filled = vec![false; reads.len()];
    let mut next = 0;
    while next < reads.len() {
        let end = reads.len().min(next + MOST);
        #[expect(clippy::indexing_slicing, reason = "next < end <= reads.len()")]
        let batch = &mut reads[next..end];
        let remote: Option<Vec<nix::sys::uio::RemoteIoVec>> = batch
            .iter()
            .map(|(address, bytes)| {
                Some(nix::sys::uio::RemoteIoVec {
                    base: usize::try_from(address.get()).ok()?,
                    len: bytes.len(),
                })
            })
            .collect();
        let Some(remote) = remote else {
            break;
        };
        let mut local: Vec<std::io::IoSliceMut<'_>> = batch
            .iter_mut()
            .map(|(_, bytes)| std::io::IoSliceMut::new(bytes))
            .collect();
        let mut left = match nix::sys::uio::process_vm_readv(
            nix::unistd::Pid::from_raw(pid.cast_signed()),
            &mut local,
            &remote,
        ) {
            Ok(read) => read,
            Err(nix::errno::Errno::EFAULT) => 0,
            Err(_) => break,
        };
        drop(local);
        let mut whole = 0;
        for (_, bytes) in batch.iter() {
            if left < bytes.len() {
                break;
            }
            left -= bytes.len();
            whole += 1;
        }
        for slot in filled.iter_mut().skip(next).take(whole) {
            *slot = true;
        }
        next += whole;
        if next < end {
            next += 1;
        }
    }
    filled
}

pub fn write_memory(pid: u32, address: u64, bytes: &[u8]) -> std::io::Result<()> {
    let remote = [nix::sys::uio::RemoteIoVec {
        base: usize::try_from(address).map_err(std::io::Error::other)?,
        len: bytes.len(),
    }];
    let written = nix::sys::uio::process_vm_writev(
        nix::unistd::Pid::from_raw(pid.cast_signed()),
        &[std::io::IoSlice::new(bytes)],
        &remote,
    )?;
    if written == bytes.len() {
        Ok(())
    } else {
        Err(std::io::Error::from(std::io::ErrorKind::WriteZero))
    }
}

pub fn tsc_is_the_clock() -> bool {
    std::fs::read_to_string("/sys/devices/system/clocksource/clocksource0/current_clocksource")
        .is_ok_and(|source| source.trim() == "tsc")
}

pub fn tsc_anchor() -> (u64, u64) {
    let monotonic = || {
        nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC).map_or(0, |time| {
            u64::try_from(time.tv_sec()).unwrap_or(0) * 1_000_000_000
                + u64::try_from(time.tv_nsec()).unwrap_or(0)
        })
    };

    let mut best = (u64::MAX, 0, 0);

    for _ in 0..4 {
        let before = monotonic();
        let tsc = sys::tsc();
        let after = monotonic();
        let width = after.saturating_sub(before);
        if width < best.0 {
            best = (width, tsc, before + width / 2);
        }
    }

    (best.1, best.2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_queue_pauses_a_clocks_sampling_but_never_a_breakpoints() {
        const LIMIT: usize = 64;
        let drain = |behind, shorten| Pass::Drain { behind, shorten };

        let breakpoint = |queued| Pass::of(queued, LIMIT, false, false);
        assert_eq!(breakpoint(0), drain(false, false));
        assert_eq!(breakpoint(LIMIT - 1), drain(false, false));
        assert_eq!(breakpoint(LIMIT), Pass::Wait);
        assert_eq!(breakpoint(2 * LIMIT), Pass::Wait);

        let clock = |queued| Pass::of(queued, LIMIT, true, true);
        assert_eq!(clock(47), drain(false, false));
        assert_eq!(clock(48), drain(false, true));
        assert_eq!(clock(LIMIT - 1), drain(false, true));
        assert_eq!(clock(LIMIT), drain(true, true));

        assert_eq!(Pass::of(LIMIT, LIMIT, true, false), drain(true, false));

        let queued = |source| {
            let options = EventOptions {
                source,
                extra_sources: Vec::new(),
                stack_bytes: 512,
                kernel: false,
                ring_pages: 1,
                switches: false,
            };
            collection_buffer(&options).is_some()
        };
        let period = Duration::from_millis(1);
        assert!(queued(Source::Clock { period }));
        assert!(queued(Source::Breakpoint {
            address: 0x1000,
            period: 1
        }));
        assert!(!queued(Source::Mappings));
    }

    #[test]
    fn sampling_is_on_while_nothing_holds_it_off() {
        use Hold::{Behind, Ended, Snapshot};

        let mut gate = Gate::default();
        let mut on = true;
        let mut seen = Vec::new();
        for (time, who, held) in [
            (30, Snapshot, true),
            (60, Snapshot, false),
            (70, Behind, true),
            (80, Snapshot, true),
            (90, Behind, false),
            (100, Snapshot, false),
            (110, Snapshot, true),
            (120, Behind, true),
            (130, Snapshot, false),
            (140, Behind, false),
            (150, Behind, true),
            (160, Ended, true),
            (170, Behind, false),
        ] {
            if let Some(now) = gate.hold(who, held, time) {
                assert_ne!(now, on, "{who:?} at {time} toggled to the same state");
                on = now;
            }
            seen.push((time, on));
        }

        assert_eq!(
            seen,
            [
                (30, false),
                (60, true),
                (70, false),
                (80, false),
                (90, false),
                (100, true),
                (110, false),
                (120, false),
                (130, false),
                (140, true),
                (150, false),
                (160, false),
                (170, false),
            ]
        );
    }

    fn mapping_end() -> u64 {
        let maps = std::fs::read_to_string("/proc/self/maps").expect("read maps");
        let ranges: Vec<(u64, u64, bool)> = maps
            .lines()
            .filter_map(|line| {
                let (range, rest) = line.split_once(' ')?;
                let (start, end) = range.split_once('-')?;
                Some((
                    u64::from_str_radix(start, 16).ok()?,
                    u64::from_str_radix(end, 16).ok()?,
                    rest.starts_with('r'),
                ))
            })
            .collect();
        ranges
            .windows(2)
            .find(|pair| pair[0].2 && pair[1].0 > pair[0].1 + 0x1000)
            .map(|pair| pair[0].1)
            .expect("a readable mapping with a gap after it")
    }

    #[test]
    fn the_mapping_at_an_address_is_its_line_of_the_map() {
        let pid = std::process::id();
        let all = mappings(pid).expect("read maps");
        assert!(all.len() > 1);

        for mapped in all.iter().filter(|mapped| mapped.path != b"[vsyscall]") {
            for address in [mapped.start, mapped.end - 1] {
                assert_eq!(
                    mapping_at(pid, address).expect("query").as_ref(),
                    Some(mapped)
                );
            }
        }

        let stack = 0_u64;
        assert_eq!(
            mapping_at(pid, (&raw const stack).addr() as u64).expect("query"),
            None
        );

        let listed: Vec<Mapped> = all
            .into_iter()
            .filter(|mapped| mapped.path != b"[vsyscall]")
            .collect();
        let mut addresses = vec![(&raw const stack).addr() as u64];
        addresses.extend(
            listed
                .iter()
                .flat_map(|mapped| [mapped.end - 1, mapped.start]),
        );
        assert_eq!(mappings_at(pid, &addresses).expect("query"), listed);
    }

    #[test]
    fn open_errors_name_their_cause_once() {
        let cause = || std::io::Error::from_raw_os_error(libc::EINVAL);
        for error in [
            OpenError::Denied {
                paranoid: "2".into(),
                error: cause(),
            },
            OpenError::Event {
                cpu: 0,
                error: cause(),
            },
            OpenError::Ring(cause()),
            OpenError::Cpus(cause()),
            OpenError::NoProcess(cause()),
        ] {
            let shown = format!("{:#}", anyhow::Error::from(error));
            assert_eq!(shown.matches("Invalid argument").count(), 1, "{shown}");
        }

        let denied = OpenError::Denied {
            paranoid: "4".into(),
            error: std::io::Error::from_raw_os_error(libc::EACCES),
        }
        .to_string();
        assert!(
            denied.contains(&super::super::syscalls::bpf::setcap_command()),
            "{denied}"
        );
        assert!(denied.contains("cap_sys_ptrace"), "{denied}");
    }

    #[test]
    fn a_full_ring_counts_the_samples_it_lost_apart_from_other_records() {
        const PERIOD_NS: u64 = 1_000_000;
        let options = EventOptions {
            source: Source::Clock {
                period: Duration::from_nanos(PERIOD_NS),
            },
            extra_sources: Vec::new(),
            stack_bytes: 512,
            kernel: false,
            ring_pages: 1,
            switches: true,
        };
        let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs/profile-switches");
        let launched = launch(
            Command::new(program),
            &options,
            &LaunchOptions::default(),
            |_, _| Ok(()),
        )
        .expect("launch the program");
        launched.gate.open().expect("open the gate");
        let status = launched
            .exit
            .join()
            .expect("the launch thread ends")
            .expect("the program exits");
        assert!(status.success(), "{status}");

        let counts = launched.events.counts();
        let possible = counts.counted / PERIOD_NS + launched.events.cpus.len() as u64;
        assert!(
            (1..=possible).contains(&counts.lost_samples),
            "lost {counts:?}, but {possible} samples were possible"
        );
        assert!(
            counts.lost_records > 10 * possible,
            "lost {counts:?}, though the ring was never read"
        );
    }

    #[test]
    fn a_reader_that_falls_behind_shortens_stacks_instead_of_pausing_sampling() {
        let (events, exit, gate, spinning) = spin_with_deep_copies();
        let status = events
            .read_while(|| {
                gate.open().expect("open the gate");
                until("stacks are shortened", || events.counts().shortened > 0);
                drop(spinning);
                exit.join()
            })
            .expect("the launch thread ends")
            .expect("the program exits");
        assert!(status.success(), "{status}");

        let counts = events.counts();
        assert_eq!(events.behind(Some(sys::monotonic())), []);
        assert!(counts.shortened > 0, "{counts:?}");

        let mut blocks = Blocks::default();
        events.drain_blocks(&mut blocks);
        assert!(blocks.filled.len() > 1, "{} blocks", blocks.filled.len());
        let (mut long, mut short) = (0, 0);
        for block in &blocks.filled {
            let mut rest = block.as_slice();
            while let Some(Ok((record, length))) = decode::next(rest) {
                rest = &rest[length..];
                if let decode::Record::Sample(sample) = record {
                    if sample.stack_asked > SHORT_STACK_BYTES as u64 {
                        long += 1;
                    } else {
                        assert_eq!(sample.stack_asked, SHORT_STACK_BYTES as u64);
                        assert!(
                            sample.user_chain().next().is_some(),
                            "a sample lost its chain"
                        );
                        short += 1;
                    }
                }
            }
            assert!(rest.is_empty(), "a record spans blocks");
        }
        assert_eq!(short, counts.shortened);
        assert!(
            long > 0 && long * 65528 < QUEUE_BYTES as u64,
            "{long} long samples"
        );
    }

    #[test]
    fn a_reader_far_behind_pauses_sampling_instead_of_losing_samples() {
        let (mut events, exit, gate, spinning) = spin_with_deep_copies();
        events.queue_bytes = 4 * 1024 * 1024;
        let (status, exited) = events.read_while(|| {
            gate.open().expect("open the gate");
            until("sampling pauses", || events.is_behind());
            drop(spinning);
            (exit.join(), sys::monotonic())
        });
        let status = status
            .expect("the launch thread ends")
            .expect("the program exits");
        assert!(status.success(), "{status}");

        let end = sys::monotonic();
        assert_eq!(events.behind(None), []);
        let spans = events.behind(Some(end));
        assert!(
            matches!(spans[..], [(start, until)] if start < exited && until == end),
            "{spans:?}, though the program exited at {exited} and the test ended at {end}"
        );
        assert_eq!(events.behind(Some(end)), []);
    }

    #[test]
    fn a_waiting_processor_wakes_when_the_reader_queues_samples() {
        let (events, exit, gate, spinning) = spin_with_deep_copies();
        let never = sys::handoff().expect("an eventfd");
        let (waited, queued, status) = events.read_while(|| {
            gate.open().expect("open the gate");
            let began = std::time::Instant::now();
            events.wait(Duration::from_secs(20), never.as_fd());
            let (waited, queued) = (began.elapsed(), events.queued());
            drop(spinning);
            (waited, queued, exit.join())
        });
        let status = status
            .expect("the launch thread ends")
            .expect("the program exits");
        assert!(status.success(), "{status}");
        assert!(queued > 0, "woke after {waited:?} with nothing queued");
        assert!(waited < Duration::from_secs(5), "waited {waited:?}");
    }

    fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what} within 20 s");
            std::thread::sleep(Duration::from_millis(1)); // sleep-ok: poll
        }
    }

    fn spin_with_deep_copies() -> (
        Events,
        JoinHandle<std::io::Result<ExitStatus>>,
        LaunchGate,
        std::io::PipeWriter,
    ) {
        let options = EventOptions {
            source: Source::Clock {
                period: Duration::from_millis(1),
            },
            extra_sources: Vec::new(),
            stack_bytes: 65528,
            kernel: false,
            ring_pages: 128,
            switches: false,
        };
        let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs/profile-switches");
        let (stop, spinning) = std::io::pipe().expect("a pipe");
        let mut command = Command::new(program);
        command.args(["0", "-1", "8"]).stdin(stop);
        let Launched {
            events, exit, gate, ..
        } = launch(command, &options, &LaunchOptions::default(), |_, _| Ok(()))
            .expect("launch the program");
        (events, exit, gate, spinning)
    }

    #[test]
    fn the_reader_does_not_spin_on_the_rings_of_an_exited_program() {
        let options = EventOptions {
            source: Source::Clock {
                period: Duration::from_millis(20),
            },
            extra_sources: Vec::new(),
            stack_bytes: 512,
            kernel: false,
            ring_pages: 16,
            switches: false,
        };
        let Launched {
            events, exit, gate, ..
        } = launch(
            Command::new("true"),
            &options,
            &LaunchOptions::default(),
            |_, _| Ok(()),
        )
        .expect("launch the program");

        events.read_while(|| {
            gate.open().expect("open the gate");
            let status = exit.join().expect("the launch thread ends").expect("wait");
            assert!(status.success(), "{status}");
            std::thread::sleep(Duration::from_millis(500)); // sleep-ok: workload
        });
        let cpu = events.reader_cpu();
        assert!(cpu < Duration::from_millis(20), "the reader took {cpu:?}");
    }

    #[test]
    fn a_program_paused_from_sampling_still_records_the_processes_it_starts() {
        let options = EventOptions {
            source: Source::Clock {
                period: Duration::from_millis(1),
            },
            extra_sources: Vec::new(),
            stack_bytes: 512,
            kernel: false,
            ring_pages: 16,
            switches: false,
        };
        let (reader, mut writer) = std::io::pipe().expect("pipe");
        let (mut said, saying) = std::io::pipe().expect("pipe");
        let mut command = Command::new("sh");
        command
            .args(["-c", "echo ready; read line; (:); :"])
            .stdin(reader)
            .stdout(saying);
        let Launched {
            events, exit, gate, ..
        } = launch(command, &options, &LaunchOptions::default(), |_, _| Ok(()))
            .expect("launch the program");

        let status = events.read_while(|| {
            gate.open().expect("open the gate");
            let mut ready = [0_u8; 6];
            std::io::Read::read_exact(&mut said, &mut ready).expect("the shell starts");
            events.hold(Hold::Snapshot, true);
            let paused = sys::monotonic();
            std::io::Write::write_all(&mut writer, b"\n").expect("release the shell");
            (exit.join(), paused)
        });
        let (status, paused) = status;
        let status = status
            .expect("the launch thread ends")
            .expect("the program exits");
        assert!(status.success(), "{status}");

        let mut records = Vec::new();
        events.drain(&mut records);
        let mut forks = 0;
        let mut rest = records.as_slice();
        while let Some(Ok((record, length))) = decode::next(rest) {
            rest = &rest[length..];
            if record.time().is_none_or(|time| time < paused) {
                continue;
            }
            assert!(!matches!(record, decode::Record::Sample(_)), "{record:?}");
            forks += usize::from(matches!(record, decode::Record::Fork { .. }));
        }
        assert_eq!(forks, 1);
    }

    #[test]
    fn each_read_is_filled_whole_or_not_at_all_and_the_rest_read_on() {
        let pid = std::process::id();
        let end = mapping_end();
        let source: Vec<[u8; 8]> = (0..1500u64).map(u64::to_le_bytes).collect();
        let at = |index: usize| crate::VirtualAddress::new(source[index].as_ptr() as u64);

        let mut plan: Vec<(crate::VirtualAddress, usize, bool)> = (0..source.len())
            .map(|index| (at(index), 8, true))
            .collect();
        plan[1] = (crate::VirtualAddress::new(end - 8), 16, false);
        plan[3] = (crate::VirtualAddress::new(end + 8), 8, false);
        plan[4] = (crate::VirtualAddress::new(end - 8), 16, false);
        plan[1023] = (crate::VirtualAddress::new(end + 8), 8, false);
        plan[1024] = (crate::VirtualAddress::new(end - 8), 16, false);

        let mut buffers: Vec<Vec<u8>> = plan.iter().map(|&(_, len, _)| vec![0xee; len]).collect();
        let mut reads: Vec<(crate::VirtualAddress, &mut [u8])> = plan
            .iter()
            .zip(buffers.iter_mut())
            .map(|(&(address, _, _), buffer)| (address, buffer.as_mut_slice()))
            .collect();
        let filled = read_memory_each(pid, &mut reads);
        drop(reads);

        let expected: Vec<bool> = plan.iter().map(|&(_, _, whole)| whole).collect();
        assert_eq!(filled, expected);
        for (index, buffer) in buffers.iter().enumerate() {
            if expected[index] {
                assert_eq!(buffer.as_slice(), &source[index], "read {index}");
            }
        }
    }

    #[test]
    fn a_process_that_is_gone_fills_no_read() {
        let mut child = std::process::Command::new("true").spawn().expect("spawn");
        let pid = child.id();
        child.wait().expect("wait");
        let mut bytes = [0; 8];
        let mut reads = [(crate::VirtualAddress::new(0x40_0000), &mut bytes[..])];
        assert_eq!(read_memory_each(pid, &mut reads), [false]);
    }

    #[test]
    fn affinity_cpus_limits_rings_to_allowed_cpus() {
        let online = online_cpus().expect("online CPUs");
        let target_cpu = online[0];
        let handle = std::thread::spawn(move || {
            let mut set = nix::sched::CpuSet::new();
            set.set(target_cpu as usize).expect("set CPU");
            nix::sched::sched_setaffinity(nix::unistd::Pid::from_raw(0), &set)
                .expect("pin thread to one CPU");

            assert_eq!(affinity_cpus(0).expect("affinity"), vec![target_cpu]);

            let options = EventOptions {
                source: Source::Clock {
                    period: Duration::from_millis(1),
                },
                extra_sources: Vec::new(),
                stack_bytes: 512,
                kernel: false,
                ring_pages: 1024,
                switches: false,
            };
            let launched = launch(
                Command::new("true"),
                &options,
                &LaunchOptions::default(),
                |_, _| Ok(()),
            )
            .expect("launch pinned target");
            assert_eq!(launched.events.ring_count(), 1);
            assert!(launched.events.pages() >= min_pages(options.stack_bytes));
            launched.gate.open().expect("open gate");
            let status = launched.exit.join().expect("join").expect("wait");
            assert!(status.success(), "{status}");
        });
        handle.join().expect("pinned thread");
    }

    #[test]
    fn a_target_pinned_with_cpu_gets_full_rings_only_on_its_cpus() {
        let online = online_cpus().expect("online CPUs");
        let options = EventOptions {
            source: Source::Clock {
                period: Duration::from_millis(1),
            },
            extra_sources: Vec::new(),
            stack_bytes: 512,
            kernel: false,
            ring_pages: 128,
            switches: false,
        };
        let launch_options = LaunchOptions {
            cpus: Some(CpuList::parse(&online[0].to_string()).expect("a CPU list")),
            ..LaunchOptions::default()
        };
        let launched = launch(Command::new("true"), &options, &launch_options, |_, _| {
            Ok(())
        })
        .expect("launch pinned target");

        // The rest keep a ring for a target that widens its own affinity.
        let fewest = min_pages(options.stack_bytes) * sys::page_size();
        let sizes: Vec<usize> = launched.events.rings.iter().map(sys::Ring::size).collect();
        assert_eq!(sizes.len(), online.len());
        assert!(sizes[0] >= fewest, "{sizes:?}");
        assert!(sizes[1..].iter().all(|&size| size == fewest), "{sizes:?}");
        assert_eq!(launched.events.pages() * sys::page_size(), sizes[0]);

        launched.gate.open().expect("open gate");
        let status = launched.exit.join().expect("join").expect("wait");
        assert!(status.success(), "{status}");
    }

    #[test]
    fn cpu_list_parses_formats_and_rejects_invalid_ranges() {
        let list = CpuList::parse(" 3, 0-2, 2 , 5-6 ").expect("parse cpu list");
        assert_eq!(list.as_slice(), &[0, 1, 2, 3, 5, 6]);
        assert_eq!(list.to_string(), "0-3,5-6");
        assert_eq!(CpuList::parse(&list.to_string()).expect("roundtrip"), list);

        for bad in [
            "",
            " ",
            "0,",
            ",1",
            "0,,2",
            "3-1",
            "1-2-3",
            "-1",
            "0-4294967295",
            "abc",
        ] {
            assert!(CpuList::parse(bad).is_err(), "expected error for '{bad}'");
        }
    }

    #[test]
    fn topdown_l2_splits_backend_bound_into_memory_and_core_for_amd_and_intel() {
        let (mem, core) = compute_amd_backend_l2(64.0, Some(750), Some(1000));
        assert!((mem.unwrap() - 48.0).abs() < 1e-9);
        assert!((core.unwrap() - 16.0).abs() < 1e-9);

        // Ratio > 1.0 clamps cleanly rather than yielding negative core bound.
        let (mem_clamped, core_clamped) = compute_amd_backend_l2(50.0, Some(1200), Some(1000));
        assert!((mem_clamped.unwrap() - 50.0).abs() < 1e-9);
        assert!((core_clamped.unwrap() - 0.0).abs() < 1e-9);

        // Missing or zero denominator yields None gracefully.
        assert_eq!(
            compute_amd_backend_l2(50.0, Some(10), Some(0)),
            (None, None)
        );
        assert_eq!(compute_amd_backend_l2(50.0, None, Some(100)), (None, None));

        let (imem, icore) = compute_intel_backend_l2(60.0, Some(450), 1000);
        assert!((imem.unwrap() - 45.0).abs() < 1e-9);
        assert!((icore.unwrap() - 15.0).abs() < 1e-9);

        // Intel mem_bound slightly exceeding backend_bound clamps cleanly.
        let (imem_c, icore_c) = compute_intel_backend_l2(40.0, Some(500), 1000);
        assert!((imem_c.unwrap() - 40.0).abs() < 1e-9);
        assert!((icore_c.unwrap() - 0.0).abs() < 1e-9);

        assert_eq!(compute_intel_backend_l2(60.0, None, 1000), (None, None));
        assert_eq!(compute_intel_backend_l2(60.0, Some(10), 0), (None, None));
    }

    #[test]
    fn read_maps_bytes_falls_back_to_task_maps_when_leader_is_empty() {
        let root =
            std::env::temp_dir().join(format!("microscope-perf-maps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let task_dir = root.join("task").join("1001");
        std::fs::create_dir_all(&task_dir).expect("create task dir");
        std::fs::write(root.join("maps"), b"").expect("write empty leader maps");
        let fallback = b"1000-2000 r-xp 00000000 00:01 7 /opt/bin/app\n";
        std::fs::write(task_dir.join("maps"), fallback).expect("write task maps");

        let bytes = read_maps_bytes_in(&root).expect("read fallback maps");
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(bytes, fallback);
    }
}
