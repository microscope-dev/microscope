use std::os::fd::{AsRawFd, OwnedFd};

use super::{descendants, sys, threads};
pub use crate::target::perf_types::{HwCounters, PerfSource as Source, PmuCounts, TopDown};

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

/// Opportunistic non-sampling hardware PMU counters attached alongside a recording.
///
/// Covers `cycles`, `instructions`, `branches`, `branch-misses`,
/// `cache-references`, `cache-misses`, and optional `TopDown` L1 pipeline
/// counters.
#[derive(Debug, Default)]
pub struct PmuCounters {
    cycles: Vec<OwnedFd>,
    instructions: Vec<OwnedFd>,
    branches: Vec<OwnedFd>,
    branch_misses: Vec<OwnedFd>,
    cache_references: Vec<OwnedFd>,
    cache_misses: Vec<OwnedFd>,
    task_clock: Vec<OwnedFd>,
    topdown: Option<TopDownBackend>,
    topdown_note: Option<String>,
}

impl PmuCounters {
    #[must_use]
    pub fn open_opportunistic(
        pid: u32,
        enable_on_exec: bool,
        exclude_kernel: bool,
        hw_counters: HwCounters,
        topdown: bool,
    ) -> Self {
        if hw_counters == HwCounters::Off && !topdown {
            return Self::default();
        }
        Self::open_for_tids(&[pid], enable_on_exec, exclude_kernel, hw_counters, topdown)
    }

    /// Opens PMU counters across every existing thread of `pid` and its
    /// descendants so attached multi-threaded targets measure all threads.
    /// Skips opening per-thread PMU counters if the process exceeds 128 threads
    /// to avoid exhausting file descriptors before BPF/syscall setup.
    #[must_use]
    pub fn open_for_process(
        pid: u32,
        exclude_kernel: bool,
        hw_counters: HwCounters,
        topdown: bool,
    ) -> Self {
        const MAX_PMU_ATTACH_THREADS: usize = 128;
        if hw_counters == HwCounters::Off && !topdown {
            return Self::default();
        }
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
        Self::open_for_tids(&tids, false, exclude_kernel, hw_counters, topdown)
    }

    fn open_for_tids(
        tids: &[u32],
        enable_on_exec: bool,
        exclude_kernel: bool,
        hw_counters: HwCounters,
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
        let (cycles, instructions) = match hw_counters {
            HwCounters::Off => (Vec::new(), Vec::new()),
            HwCounters::Basic | HwCounters::All => (
                open_hw(sys::COUNT_HW_CPU_CYCLES),
                open_hw(sys::COUNT_HW_INSTRUCTIONS),
            ),
        };
        let (branches, branch_misses, cache_references, cache_misses) = match hw_counters {
            HwCounters::All => (
                open_hw(sys::COUNT_HW_BRANCH_INSTRUCTIONS),
                open_hw(sys::COUNT_HW_BRANCH_MISSES),
                open_hw(sys::COUNT_HW_CACHE_REFERENCES),
                open_hw(sys::COUNT_HW_CACHE_MISSES),
            ),
            HwCounters::Off | HwCounters::Basic => (Vec::new(), Vec::new(), Vec::new(), Vec::new()),
        };
        let task_clock: Vec<OwnedFd> = if hw_counters == HwCounters::Off {
            Vec::new()
        } else {
            tids.iter()
                .filter_map(|&tid| {
                    sys::open_counter(
                        tid,
                        sys::TYPE_SOFTWARE,
                        sys::COUNT_SW_TASK_CLOCK,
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
            cycles,
            instructions,
            branches,
            branch_misses,
            cache_references,
            cache_misses,
            task_clock,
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
            .chain(&self.cache_misses)
            .chain(&self.task_clock);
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
            task_clock_ns: sum_counters(&self.task_clock),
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
pub(super) fn compute_amd_backend_l2(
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
pub(super) fn compute_intel_backend_l2(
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

fn may_open_kernel_counter() -> bool {
    const CAP_SYS_ADMIN: u32 = 21;
    const CAP_PERFMON: u32 = 38;
    std::fs::read("/proc/self/status")
        .ok()
        .and_then(|status| super::super::proc_status::hex_field(&status, b"CapEff:"))
        .is_some_and(|eff| eff & ((1_u64 << CAP_SYS_ADMIN) | (1_u64 << CAP_PERFMON)) != 0)
}

/// Opens a hardware `cycles` counter covering both user and kernel modes so
/// user-only cycle sampling (`--no-kernel-stacks`) still knows total cycles.
///
/// Only attempted when this process holds `CAP_PERFMON` or `CAP_SYS_ADMIN`, so
/// unprivileged recordings never issue a `perf_event_open` without
/// `EXCLUDE_KERNEL` and instead use [`ProcCpuTracker`].
pub(super) fn open_total_cycles_counter(pid: u32, start: u64) -> Option<OwnedFd> {
    if !may_open_kernel_counter() {
        return None;
    }
    let enable_on_exec = (start & sys::flag::ENABLE_ON_EXEC) != 0;
    let fd = sys::open_counter(
        pid,
        sys::TYPE_HARDWARE,
        sys::COUNT_HW_CPU_CYCLES,
        enable_on_exec,
        false,
    )
    .ok()?;
    if !enable_on_exec && (start & sys::flag::DISABLED) != 0 {
        let _ = sys::enable(&fd, false);
    }
    Some(fd)
}

/// Fallback user/kernel CPU tick tracker from `/proc/<pid>/stat` for unprivileged
/// hardware `cycles` sampling where `exclude_kernel = 0` returns `EACCES`.
#[derive(Debug, Default)]
pub(super) struct ProcCpuTracker {
    pids: Vec<u32>,
    baseline: Vec<(u64, u64)>,
    latest: Vec<(u64, u64)>,
}

impl ProcCpuTracker {
    pub(super) fn launch(pid: u32) -> Self {
        Self {
            pids: vec![pid],
            baseline: vec![(0, 0)],
            latest: vec![(0, 0)],
        }
    }

    pub(super) fn attach(pids: &[u32]) -> Self {
        let initial: Vec<(u64, u64)> = pids
            .iter()
            .map(|&pid| read_proc_stat_cpu(pid).unwrap_or((0, 0)))
            .collect();
        Self {
            pids: pids.to_vec(),
            baseline: initial.clone(),
            latest: initial,
        }
    }

    pub(super) fn sample(&mut self) {
        for (idx, &pid) in self.pids.iter().enumerate() {
            if let Some(current) = read_proc_stat_cpu(pid)
                && let Some(slot) = self.latest.get_mut(idx)
            {
                slot.0 = slot.0.max(current.0);
                slot.1 = slot.1.max(current.1);
            }
        }
    }

    pub(super) fn delta(&self) -> Option<(u64, u64)> {
        let (mut user, mut kernel) = (0_u64, 0_u64);
        for (&(u0, k0), &(u1, k1)) in self.baseline.iter().zip(&self.latest) {
            user = user.saturating_add(u1.saturating_sub(u0));
            kernel = kernel.saturating_add(k1.saturating_sub(k0));
        }
        (user > 0 || kernel > 0).then_some((user, kernel))
    }
}

fn read_proc_stat_cpu(pid: u32) -> Option<(u64, u64)> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat_cpu(&text)
}

fn parse_proc_stat_cpu(text: &str) -> Option<(u64, u64)> {
    let after_comm = text.rsplit_once(')')?.1;
    let mut fields = after_comm.split_whitespace();
    // After `comm`, index 0 is `state` (field 3 in proc(5)):
    // utime=14 (idx 11), stime=15 (idx 12), cutime=16 (idx 13), cstime=17 (idx 14).
    let user_ticks: u64 = fields.nth(11)?.parse().ok()?;
    let kernel_ticks: u64 = fields.next()?.parse().ok()?;
    let child_user: u64 = fields.next()?.parse().ok()?;
    let child_kernel: u64 = fields.next()?.parse().ok()?;
    Some((
        user_ticks.saturating_add(child_user),
        kernel_ticks.saturating_add(child_kernel),
    ))
}

pub(super) fn tick_nanos() -> Option<u64> {
    let per_second = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
        .ok()
        .flatten()
        .and_then(|ticks| u64::try_from(ticks).ok())
        .filter(|ticks| *ticks > 0)?;
    Some(1_000_000_000 / per_second)
}

/// Conservative upper bound on unsampled kernel nanoseconds for Linux
/// `cpu-clock` (`exclude_kernel = 1`), derived from `/proc/<pid>/stat` ticks.
///
/// Accounts for 1 tick of quantization headroom plus any `counted` time not
/// yet observed in `/proc/<pid>/stat` (such as a late burst before exit or
/// unreaped children), so real kernel time is never under-attributed while
/// software-clock hrtimer slip (e.g. inside a KVM guest) is bounded.
pub(super) fn clock_kernel_cap(
    counted: u64,
    user_ticks: u64,
    kernel_ticks: u64,
    tick_ns: u64,
) -> Option<u64> {
    let total_ticks = user_ticks.saturating_add(kernel_ticks);
    if counted == 0 || tick_ns == 0 || total_ticks == 0 {
        return None;
    }
    let proc_ns = u128::from(total_ticks) * u128::from(tick_ns);
    let counted_u128 = u128::from(counted);
    // Ignore `/proc/<pid>/stat` if its ticks exceed `counted` by more than 2
    // ticks (for example, a pre-attach child reaped during an attach session).
    if proc_ns > counted_u128 + 2 * u128::from(tick_ns) {
        return None;
    }
    let unobserved = counted_u128.saturating_sub(proc_ns);
    let bound = u128::from(kernel_ticks.saturating_add(1)) * u128::from(tick_ns) + unobserved;
    let cap = u64::try_from(bound).unwrap_or(u64::MAX);
    (cap < counted).then_some(cap)
}

#[cfg(test)]
mod proc_cpu_tests {
    use super::{clock_kernel_cap, parse_proc_stat_cpu};

    #[test]
    fn parses_user_and_kernel_ticks_with_spaces_and_parens_in_comm() {
        let stat = "1234 (py (worker) 1) R 1 2 3 4 5 6 7 8 9 10 42 18 5 7 20 0 1 0 99";
        assert_eq!(parse_proc_stat_cpu(stat), Some((47, 25)));
    }

    #[test]
    fn clock_kernel_cap_bounds_pure_user_hrtimer_slip_without_hiding_kernel_time() {
        const TICK: u64 = 10_000_000;

        // Pure user workload (1.127s counted, 111 user ticks, 0 kernel ticks):
        // bound = 1 tick headroom (10ms) + 17ms unobserved = 27ms.
        assert_eq!(
            clock_kernel_cap(1_127_000_000, 111, 0, TICK),
            Some(27_000_000)
        );

        // 50/50 user/kernel workload (1.000s counted, 49 user, 49 kernel):
        // bound = 500ms + 20ms unobserved = 520ms (preserves all real kernel time).
        assert_eq!(
            clock_kernel_cap(1_000_000_000, 49, 49, TICK),
            Some(520_000_000)
        );

        // Late unobserved tail (polled at 420ms, exited at 500ms after 80ms kernel):
        // bound = 10ms + 80ms unobserved = 90ms (never under-reports the tail).
        assert_eq!(clock_kernel_cap(500_000_000, 42, 0, TICK), Some(90_000_000));

        // Unreaped children (parent saw 10ms user while counted is 500ms):
        // bound = 10ms + 490ms = 500ms >= counted -> None (no cap applied).
        assert_eq!(clock_kernel_cap(500_000_000, 1, 0, TICK), None);

        // Pre-attach reaped child skew (proc ticks far exceed counted): ignored.
        assert_eq!(clock_kernel_cap(500_000_000, 200, 0, TICK), None);
    }
}
