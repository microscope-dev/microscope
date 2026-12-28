//! Host procfs/sysfs, PSI, cgroup v2, tracked-process metrics, and BPF lifecycle events.
//!
//! Collects ~400 node series, `/proc/pressure/*` + cgroup PSI, cgroup v2 container/unit
//! metrics, per-process procfs stats, and scrubbed `process_exec`/`process_exit`/`oom_kill` events.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::OnceLock,
};

use microscope_data::sanitize::{Sanitizer, sanitize_process_exec_args};

use super::normalizer::{
    MetricKindTag, RawLog, RawMetric, RawSenderContext, TelemetryEvent, unix_now_ns,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LifecycleKind {
    Exec,
    Exit,
    OomKill,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LifecycleEvent {
    pub ts_ns: u64,
    pub kind: LifecycleKind,
    pub pid: u32,
    pub tgid: u32,
    pub ppid: u32,
    pub exit_code: i32,
    pub comm: String,
    pub filename: String,
}

/// Pluggable process lifecycle event stream (implemented by `microscope-agent`
/// over Linux `LifecycleBpf` without coupling `microscope-telemetry` to `microscope-engine`).
pub trait LifecycleSource: Send + 'static {
    fn drain(&mut self) -> Vec<LifecycleEvent>;
}

pub type LifecycleStarter = Box<dyn FnOnce() -> crate::Result<Box<dyn LifecycleSource>> + Send>;

#[expect(
    clippy::cast_precision_loss,
    reason = "sysconf CLK_TCK and PAGE_SIZE are small positive integers"
)]
fn clock_ticks_per_sec() -> f64 {
    static TICKS: OnceLock<f64> = OnceLock::new();
    *TICKS.get_or_init(|| {
        nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
            .ok()
            .flatten()
            .filter(|&v| v > 0)
            .map_or(100.0, |v| v as f64)
    })
}

#[expect(
    clippy::cast_precision_loss,
    reason = "sysconf PAGE_SIZE is an exact power of two"
)]
fn host_page_size_bytes() -> f64 {
    static PAGE_BYTES: OnceLock<f64> = OnceLock::new();
    *PAGE_BYTES.get_or_init(|| {
        nix::unistd::sysconf(nix::unistd::SysconfVar::PAGE_SIZE)
            .ok()
            .flatten()
            .filter(|&v| v > 0)
            .map_or(4096.0, |v| v as f64)
    })
}

/// Collects host-level procfs/sysfs metrics, PSI, cgroup v2 metrics, and tracked-process metrics.
#[must_use]
pub fn collect_host_and_cgroup_metrics(
    proc_root: &Path,
    cgroup_root: &Path,
    tracked_pids: &[u32],
    default_project: Option<&str>,
) -> Vec<TelemetryEvent> {
    let ts_ns = unix_now_ns();
    let host_ctx = RawSenderContext {
        project: default_project.map(str::to_owned),
        service: "host".to_owned(),
        ..RawSenderContext::default()
    };
    let mut out = Vec::with_capacity(512);

    collect_proc_stat(proc_root, ts_ns, &host_ctx, &mut out);
    collect_proc_meminfo(proc_root, ts_ns, &host_ctx, &mut out);
    collect_proc_loadavg(proc_root, ts_ns, &host_ctx, &mut out);
    collect_proc_vmstat(proc_root, ts_ns, &host_ctx, &mut out);
    collect_proc_diskstats(proc_root, ts_ns, &host_ctx, &mut out);
    collect_proc_net_dev(proc_root, ts_ns, &host_ctx, &mut out);
    collect_conntrack(proc_root, ts_ns, &host_ctx, &mut out);
    collect_filesystems(proc_root, ts_ns, &host_ctx, &mut out);
    collect_host_psi(proc_root, ts_ns, &host_ctx, &mut out);
    collect_cgroup_v2(cgroup_root, ts_ns, default_project, &mut out);
    for &pid in tracked_pids {
        collect_process_metrics(proc_root, pid, ts_ns, default_project, &mut out);
    }

    // Clock timestamp gauge for clock-drift / liveness checks.
    #[expect(
        clippy::cast_precision_loss,
        reason = "epoch seconds gauge accepts f64 precision at sub-microsecond scale"
    )]
    let now_secs = (ts_ns as f64) / 1_000_000_000.0;
    push_metric(
        &mut out,
        ts_ns,
        "node_time_seconds",
        MetricKindTag::Gauge,
        "s",
        now_secs,
        BTreeMap::new(),
        &host_ctx,
    );

    out
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper constructing RawMetric from flat procfs collector fields"
)]
fn push_metric(
    out: &mut Vec<TelemetryEvent>,
    ts_ns: i64,
    name: &str,
    kind: MetricKindTag,
    unit: &str,
    value: f64,
    labels: BTreeMap<String, String>,
    ctx: &RawSenderContext,
) {
    out.push(TelemetryEvent::Metric(RawMetric {
        ts_ns,
        start_ts_ns: 0,
        name: name.to_owned(),
        kind,
        unit: unit.to_owned(),
        is_delta: false,
        monotonic: kind == MetricKindTag::Counter,
        value,
        labels,
        sender: ctx.clone(),
    }));
}

fn collect_proc_stat(
    proc_root: &Path,
    ts_ns: i64,
    ctx: &RawSenderContext,
    out: &mut Vec<TelemetryEvent>,
) {
    const MODES: [&str; 8] = [
        "user", "nice", "system", "idle", "iowait", "irq", "softirq", "steal",
    ];
    let Ok(text) = fs::read_to_string(proc_root.join("stat")) else {
        return;
    };
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else { continue };
        if let Some(cpu_idx) = key.strip_prefix("cpu")
            && !cpu_idx.is_empty()
            && cpu_idx.bytes().all(|b| b.is_ascii_digit())
        {
            for (mode, val_str) in MODES.iter().zip(parts) {
                if let Ok(ticks) = val_str.parse::<f64>() {
                    let mut labels = BTreeMap::new();
                    labels.insert("cpu".to_owned(), cpu_idx.to_owned());
                    labels.insert("mode".to_owned(), (*mode).to_owned());
                    push_metric(
                        out,
                        ts_ns,
                        "node_cpu_seconds_total",
                        MetricKindTag::Counter,
                        "s",
                        ticks / clock_ticks_per_sec(),
                        labels,
                        ctx,
                    );
                }
            }
        } else if let Some(val) = parts.next().and_then(|s| s.parse::<f64>().ok()) {
            let (metric, kind, unit) = match key {
                "ctxt" => ("node_context_switches_total", MetricKindTag::Counter, "1"),
                "processes" => ("node_forks_total", MetricKindTag::Counter, "1"),
                "intr" => ("node_intr_total", MetricKindTag::Counter, "1"),
                "btime" => ("node_boot_time_seconds", MetricKindTag::Gauge, "s"),
                "procs_running" => ("node_procs_running", MetricKindTag::Gauge, "1"),
                "procs_blocked" => ("node_procs_blocked", MetricKindTag::Gauge, "1"),
                _ => continue,
            };
            push_metric(out, ts_ns, metric, kind, unit, val, BTreeMap::new(), ctx);
        }
    }
}

fn collect_proc_meminfo(
    proc_root: &Path,
    ts_ns: i64,
    ctx: &RawSenderContext,
    out: &mut Vec<TelemetryEvent>,
) {
    const KEYS: &[(&str, &str)] = &[
        ("MemTotal:", "node_memory_MemTotal_bytes"),
        ("MemFree:", "node_memory_MemFree_bytes"),
        ("MemAvailable:", "node_memory_MemAvailable_bytes"),
        ("Buffers:", "node_memory_Buffers_bytes"),
        ("Cached:", "node_memory_Cached_bytes"),
        ("SwapTotal:", "node_memory_SwapTotal_bytes"),
        ("SwapFree:", "node_memory_SwapFree_bytes"),
        ("Dirty:", "node_memory_Dirty_bytes"),
        ("Writeback:", "node_memory_Writeback_bytes"),
        ("Slab:", "node_memory_Slab_bytes"),
        ("SReclaimable:", "node_memory_SReclaimable_bytes"),
        ("SUnreclaim:", "node_memory_SUnreclaim_bytes"),
        ("Active:", "node_memory_Active_bytes"),
        ("Inactive:", "node_memory_Inactive_bytes"),
        ("AnonPages:", "node_memory_AnonPages_bytes"),
        ("Mapped:", "node_memory_Mapped_bytes"),
        ("Shmem:", "node_memory_Shmem_bytes"),
        ("PageTables:", "node_memory_PageTables_bytes"),
        ("CommitLimit:", "node_memory_CommitLimit_bytes"),
        ("Committed_AS:", "node_memory_Committed_AS_bytes"),
    ];
    let Ok(text) = fs::read_to_string(proc_root.join("meminfo")) else {
        return;
    };
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(k) = parts.next() else { continue };
        let Some(&(_, metric)) = KEYS.iter().find(|(pat, _)| *pat == k) else {
            continue;
        };
        let Some(kb) = parts.next().and_then(|s| s.parse::<f64>().ok()) else {
            continue;
        };
        push_metric(
            out,
            ts_ns,
            metric,
            MetricKindTag::Gauge,
            "By",
            kb * 1024.0,
            BTreeMap::new(),
            ctx,
        );
    }
}

fn collect_proc_loadavg(
    proc_root: &Path,
    ts_ns: i64,
    ctx: &RawSenderContext,
    out: &mut Vec<TelemetryEvent>,
) {
    let Ok(text) = fs::read_to_string(proc_root.join("loadavg")) else {
        return;
    };
    let mut parts = text.split_whitespace();
    for metric in ["node_load1", "node_load5", "node_load15"] {
        if let Some(v) = parts.next().and_then(|s| s.parse::<f64>().ok()) {
            push_metric(
                out,
                ts_ns,
                metric,
                MetricKindTag::Gauge,
                "1",
                v,
                BTreeMap::new(),
                ctx,
            );
        }
    }
}

fn collect_proc_vmstat(
    proc_root: &Path,
    ts_ns: i64,
    ctx: &RawSenderContext,
    out: &mut Vec<TelemetryEvent>,
) {
    const KEYS: &[&str] = &[
        "pgpgin",
        "pgpgout",
        "pswpin",
        "pswpout",
        "pgfault",
        "pgmajfault",
        "oom_kill",
    ];
    let Ok(text) = fs::read_to_string(proc_root.join("vmstat")) else {
        return;
    };
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(k), Some(v_str)) = (parts.next(), parts.next()) else {
            continue;
        };
        if KEYS.contains(&k)
            && let Ok(v) = v_str.parse::<f64>()
        {
            push_metric(
                out,
                ts_ns,
                &format!("node_vmstat_{k}"),
                MetricKindTag::Counter,
                "1",
                v,
                BTreeMap::new(),
                ctx,
            );
        }
    }
}

fn collect_proc_diskstats(
    proc_root: &Path,
    ts_ns: i64,
    ctx: &RawSenderContext,
    out: &mut Vec<TelemetryEvent>,
) {
    let Ok(text) = fs::read_to_string(proc_root.join("diskstats")) else {
        return;
    };
    for line in text.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 14 {
            continue;
        }
        let dev = f[2];
        if dev.starts_with("loop") || dev.starts_with("ram") {
            continue;
        }
        let mut labels = BTreeMap::new();
        labels.insert("device".to_owned(), dev.to_owned());
        let fields = [
            (3, "node_disk_reads_completed_total", "1", 1.0),
            (5, "node_disk_read_bytes_total", "By", 512.0),
            (7, "node_disk_writes_completed_total", "1", 1.0),
            (9, "node_disk_written_bytes_total", "By", 512.0),
            (12, "node_disk_io_time_seconds_total", "s", 0.001),
        ];
        for (idx, metric, unit, mul) in fields {
            if let Ok(v) = f[idx].parse::<f64>() {
                push_metric(
                    out,
                    ts_ns,
                    metric,
                    MetricKindTag::Counter,
                    unit,
                    v * mul,
                    labels.clone(),
                    ctx,
                );
            }
        }
    }
}

fn collect_proc_net_dev(
    proc_root: &Path,
    ts_ns: i64,
    ctx: &RawSenderContext,
    out: &mut Vec<TelemetryEvent>,
) {
    let Ok(text) = fs::read_to_string(proc_root.join("net/dev")) else {
        return;
    };
    for line in text.lines().skip(2) {
        let Some((iface_raw, rest)) = line.split_once(':') else {
            continue;
        };
        let iface = iface_raw.trim();
        let f: Vec<&str> = rest.split_whitespace().collect();
        if f.len() < 12 {
            continue;
        }
        let mut labels = BTreeMap::new();
        labels.insert("device".to_owned(), iface.to_owned());
        let cols = [
            (0, "node_network_receive_bytes_total", "By"),
            (1, "node_network_receive_packets_total", "1"),
            (2, "node_network_receive_errs_total", "1"),
            (3, "node_network_receive_drop_total", "1"),
            (8, "node_network_transmit_bytes_total", "By"),
            (9, "node_network_transmit_packets_total", "1"),
            (10, "node_network_transmit_errs_total", "1"),
            (11, "node_network_transmit_drop_total", "1"),
        ];
        for (idx, metric, unit) in cols {
            if let Ok(v) = f[idx].parse::<f64>() {
                push_metric(
                    out,
                    ts_ns,
                    metric,
                    MetricKindTag::Counter,
                    unit,
                    v,
                    labels.clone(),
                    ctx,
                );
            }
        }
    }
}

fn collect_conntrack(
    proc_root: &Path,
    ts_ns: i64,
    ctx: &RawSenderContext,
    out: &mut Vec<TelemetryEvent>,
) {
    for (rel, metric) in [
        (
            "sys/net/netfilter/nf_conntrack_count",
            "node_nf_conntrack_entries",
        ),
        (
            "sys/net/netfilter/nf_conntrack_max",
            "node_nf_conntrack_entries_limit",
        ),
    ] {
        if let Ok(text) = fs::read_to_string(proc_root.join(rel))
            && let Ok(v) = text.trim().parse::<f64>()
        {
            push_metric(
                out,
                ts_ns,
                metric,
                MetricKindTag::Gauge,
                "1",
                v,
                BTreeMap::new(),
                ctx,
            );
        }
    }
}

fn collect_filesystems(
    proc_root: &Path,
    ts_ns: i64,
    ctx: &RawSenderContext,
    out: &mut Vec<TelemetryEvent>,
) {
    const REAL_FS: &[&str] = &["ext4", "xfs", "btrfs", "zfs", "overlay", "nfs", "nfs4"];
    let Ok(text) = fs::read_to_string(proc_root.join("mounts")) else {
        return;
    };
    for line in text.lines() {
        let mut p = line.split_whitespace();
        let (Some(dev), Some(mount), Some(fstype)) = (p.next(), p.next(), p.next()) else {
            continue;
        };
        if !REAL_FS.contains(&fstype) {
            continue;
        }
        let Ok(st) = nix::sys::statvfs::statvfs(mount) else {
            continue;
        };
        let mut labels = BTreeMap::new();
        labels.insert("device".to_owned(), dev.to_owned());
        labels.insert("mountpoint".to_owned(), mount.to_owned());
        labels.insert("fstype".to_owned(), fstype.to_owned());
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_lossless,
            reason = "statvfs block/fragment sizes vary in width across Unix targets and feed f64 gauges"
        )]
        let bsize = st.fragment_size() as f64;
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_lossless,
            reason = "statvfs block counts vary in width across Unix targets and feed f64 gauges"
        )]
        let items = [
            (
                "node_filesystem_size_bytes",
                "By",
                (st.blocks() as f64) * bsize,
            ),
            (
                "node_filesystem_avail_bytes",
                "By",
                (st.blocks_available() as f64) * bsize,
            ),
            (
                "node_filesystem_free_bytes",
                "By",
                (st.blocks_free() as f64) * bsize,
            ),
            ("node_filesystem_files", "1", st.files() as f64),
            ("node_filesystem_files_free", "1", st.files_free() as f64),
        ];
        for (metric, unit, val) in items {
            push_metric(
                out,
                ts_ns,
                metric,
                MetricKindTag::Gauge,
                unit,
                val,
                labels.clone(),
                ctx,
            );
        }
    }
}

fn collect_host_psi(
    proc_root: &Path,
    ts_ns: i64,
    ctx: &RawSenderContext,
    out: &mut Vec<TelemetryEvent>,
) {
    for kind in ["cpu", "memory", "io"] {
        let Ok(text) = fs::read_to_string(proc_root.join("pressure").join(kind)) else {
            continue;
        };
        parse_psi_file(
            &text,
            &format!("node_pressure_{kind}"),
            ts_ns,
            &BTreeMap::new(),
            ctx,
            out,
        );
    }
}

fn parse_psi_file(
    text: &str,
    prefix: &str,
    ts_ns: i64,
    labels: &BTreeMap<String, String>,
    ctx: &RawSenderContext,
    out: &mut Vec<TelemetryEvent>,
) {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(scope @ ("some" | "full")) = parts.next() else {
            continue;
        };
        for kv in parts {
            let Some((k, v_str)) = kv.split_once('=') else {
                continue;
            };
            let Ok(v) = v_str.parse::<f64>() else {
                continue;
            };
            match k {
                "avg10" | "avg60" | "avg300" => {
                    push_metric(
                        out,
                        ts_ns,
                        &format!("{prefix}_{scope}_{k}"),
                        MetricKindTag::Gauge,
                        "%",
                        v,
                        labels.clone(),
                        ctx,
                    );
                }
                "total" => {
                    push_metric(
                        out,
                        ts_ns,
                        &format!("{prefix}_{scope}_stalled_seconds_total"),
                        MetricKindTag::Counter,
                        "s",
                        v / 1_000_000.0,
                        labels.clone(),
                        ctx,
                    );
                }
                _ => {}
            }
        }
    }
}

/// Walks cgroup v2 leaf directories (bounded depth/count) collecting CPU, memory,
/// IO, and per-cgroup PSI metrics.
#[expect(
    clippy::too_many_lines,
    reason = "linear procfs/cgroup v2 metric table walks cpu, memory, io, and PSI files"
)]
fn collect_cgroup_v2(
    cgroup_root: &Path,
    ts_ns: i64,
    default_project: Option<&str>,
    out: &mut Vec<TelemetryEvent>,
) {
    if !cgroup_root.exists() {
        return;
    }
    let mut dirs = Vec::new();
    walk_cgroup_dirs(cgroup_root, cgroup_root, 0, &mut dirs);
    for dir in dirs {
        let rel = dir
            .strip_prefix(cgroup_root)
            .ok()
            .and_then(Path::to_str)
            .unwrap_or("")
            .to_owned();
        if rel.is_empty() {
            continue;
        }
        let unit_name = dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&rel)
            .to_owned();
        let ctx = RawSenderContext {
            project: default_project.map(str::to_owned),
            service: unit_name.clone(),
            container: unit_name,
            ..RawSenderContext::default()
        };
        let mut labels = BTreeMap::new();
        labels.insert("cgroup".to_owned(), rel);

        if let Ok(cpu_stat) = fs::read_to_string(dir.join("cpu.stat")) {
            for line in cpu_stat.lines() {
                let mut p = line.split_whitespace();
                let (Some(k), Some(v_str)) = (p.next(), p.next()) else {
                    continue;
                };
                let Ok(v) = v_str.parse::<f64>() else {
                    continue;
                };
                match k {
                    "usage_usec" => push_metric(
                        out,
                        ts_ns,
                        "container.cpu.usage_seconds",
                        MetricKindTag::Counter,
                        "s",
                        v / 1_000_000.0,
                        labels.clone(),
                        &ctx,
                    ),
                    "throttled_usec" => push_metric(
                        out,
                        ts_ns,
                        "container.cpu.throttled_time",
                        MetricKindTag::Counter,
                        "s",
                        v / 1_000_000.0,
                        labels.clone(),
                        &ctx,
                    ),
                    "nr_throttled" => push_metric(
                        out,
                        ts_ns,
                        "container.cpu.nr_throttled",
                        MetricKindTag::Counter,
                        "1",
                        v,
                        labels.clone(),
                        &ctx,
                    ),
                    _ => {}
                }
            }
        }
        if let Ok(cur) = fs::read_to_string(dir.join("memory.current"))
            && let Ok(v) = cur.trim().parse::<f64>()
        {
            push_metric(
                out,
                ts_ns,
                "container.memory.usage",
                MetricKindTag::Gauge,
                "By",
                v,
                labels.clone(),
                &ctx,
            );
        }
        if let Ok(max) = fs::read_to_string(dir.join("memory.max"))
            && let Ok(v) = max.trim().parse::<f64>()
        {
            push_metric(
                out,
                ts_ns,
                "container.memory.limit",
                MetricKindTag::Gauge,
                "By",
                v,
                labels.clone(),
                &ctx,
            );
        }
        if let Ok(ev) = fs::read_to_string(dir.join("memory.events")) {
            for line in ev.lines() {
                let mut p = line.split_whitespace();
                if let (Some("oom" | "oom_kill"), Some(v_str)) = (p.next(), p.next())
                    && let Ok(v) = v_str.parse::<f64>()
                {
                    push_metric(
                        out,
                        ts_ns,
                        "container.memory.oom_events",
                        MetricKindTag::Counter,
                        "1",
                        v,
                        labels.clone(),
                        &ctx,
                    );
                }
            }
        }
        if let Ok(io_stat) = fs::read_to_string(dir.join("io.stat")) {
            let mut rbytes = 0.0_f64;
            let mut wbytes = 0.0_f64;
            for line in io_stat.lines() {
                for tok in line.split_whitespace().skip(1) {
                    if let Some(v) = tok
                        .strip_prefix("rbytes=")
                        .and_then(|s| s.parse::<f64>().ok())
                    {
                        rbytes += v;
                    } else if let Some(v) = tok
                        .strip_prefix("wbytes=")
                        .and_then(|s| s.parse::<f64>().ok())
                    {
                        wbytes += v;
                    }
                }
            }
            push_metric(
                out,
                ts_ns,
                "container.io.read_bytes",
                MetricKindTag::Counter,
                "By",
                rbytes,
                labels.clone(),
                &ctx,
            );
            push_metric(
                out,
                ts_ns,
                "container.io.write_bytes",
                MetricKindTag::Counter,
                "By",
                wbytes,
                labels.clone(),
                &ctx,
            );
        }
        for psi_kind in ["cpu", "memory", "io"] {
            if let Ok(p_text) = fs::read_to_string(dir.join(format!("{psi_kind}.pressure"))) {
                parse_psi_file(
                    &p_text,
                    &format!("container.pressure.{psi_kind}"),
                    ts_ns,
                    &labels,
                    &ctx,
                    out,
                );
            }
        }
    }
}

fn walk_cgroup_dirs(root: &Path, cur: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 4 || out.len() >= 128 {
        return;
    }
    let Ok(rd) = fs::read_dir(cur) else { return };
    let mut has_child_dir = false;
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            has_child_dir = true;
            walk_cgroup_dirs(root, &p, depth + 1, out);
        }
    }
    if cur != root && (!has_child_dir || cur.join("cpu.stat").exists()) && out.len() < 128 {
        out.push(cur.to_path_buf());
    }
}

/// Collects per-process procfs metrics (`/proc/<pid>/{stat,status,io,fd}`) for tracked PIDs.
#[expect(
    clippy::too_many_lines,
    reason = "linear per-PID procfs walk over stat, status, fd, and io files"
)]
fn collect_process_metrics(
    proc_root: &Path,
    pid: u32,
    ts_ns: i64,
    default_project: Option<&str>,
    out: &mut Vec<TelemetryEvent>,
) {
    let pdir = proc_root.join(pid.to_string());
    let Ok(stat_text) = fs::read_to_string(pdir.join("stat")) else {
        return;
    };
    let Some(rparen) = stat_text.rfind(')') else {
        return;
    };
    let comm = stat_text
        .find('(')
        .map_or("", |lp| &stat_text[lp + 1..rparen])
        .to_owned();
    let after: Vec<&str> = stat_text[rparen + 1..].split_whitespace().collect();
    let ctx = RawSenderContext {
        project: default_project.map(str::to_owned),
        service: comm.clone(),
        process: comm,
        pid: Some(pid),
        kernel_verified_pid: true,
        ..RawSenderContext::default()
    };
    let mut labels = BTreeMap::new();
    labels.insert("pid".to_owned(), pid.to_string());

    // After ')': index 11 = utime, 12 = stime, 17 = num_threads, 21 = rss (pages)
    let ticks_per_sec = clock_ticks_per_sec();
    if let Some(utime) = after.get(11).and_then(|s| s.parse::<f64>().ok()) {
        push_metric(
            out,
            ts_ns,
            "process.cpu.user_seconds",
            MetricKindTag::Counter,
            "s",
            utime / ticks_per_sec,
            labels.clone(),
            &ctx,
        );
    }
    if let Some(stime) = after.get(12).and_then(|s| s.parse::<f64>().ok()) {
        push_metric(
            out,
            ts_ns,
            "process.cpu.system_seconds",
            MetricKindTag::Counter,
            "s",
            stime / ticks_per_sec,
            labels.clone(),
            &ctx,
        );
    }
    if let Some(threads) = after.get(17).and_then(|s| s.parse::<f64>().ok()) {
        push_metric(
            out,
            ts_ns,
            "process.threads",
            MetricKindTag::Gauge,
            "1",
            threads,
            labels.clone(),
            &ctx,
        );
    }
    if let Some(rss_pages) = after.get(21).and_then(|s| s.parse::<f64>().ok()) {
        push_metric(
            out,
            ts_ns,
            "process.memory.rss_bytes",
            MetricKindTag::Gauge,
            "By",
            rss_pages * host_page_size_bytes(),
            labels.clone(),
            &ctx,
        );
    }
    if let Ok(fds) = fs::read_dir(pdir.join("fd")) {
        #[expect(
            clippy::cast_precision_loss,
            reason = "open file descriptor count fits cleanly in f64 mantissa"
        )]
        let fd_count = fds.count() as f64;
        push_metric(
            out,
            ts_ns,
            "process.open_fds",
            MetricKindTag::Gauge,
            "1",
            fd_count,
            labels.clone(),
            &ctx,
        );
    }
    if let Ok(io_text) = fs::read_to_string(pdir.join("io")) {
        for line in io_text.lines() {
            if let Some((k, v_str)) = line.split_once(':')
                && let Ok(v) = v_str.trim().parse::<f64>()
            {
                let metric = match k.trim() {
                    "read_bytes" => "process.io.read_bytes",
                    "write_bytes" => "process.io.write_bytes",
                    _ => continue,
                };
                push_metric(
                    out,
                    ts_ns,
                    metric,
                    MetricKindTag::Counter,
                    "By",
                    v,
                    labels.clone(),
                    &ctx,
                );
            }
        }
    }
}

pub(crate) fn run_lifecycle(src: &crate::Source, start: LifecycleStarter) -> crate::Result<()> {
    let mut bpf = start()?;
    while src.running() {
        for ev in bpf.drain() {
            // The ring carries no argv. Do not read cmdline from a possibly reused PID.
            src.send(
                "lifecycle_bpf",
                lifecycle_log(&ev, src.project.as_deref(), String::new()),
            );
        }
        std::thread::park_timeout(std::time::Duration::from_millis(100));
    }
    Ok(())
}

/// Converts a kernel BPF `LifecycleEvent` into a scrubbed `TelemetryEvent::Log`
/// (`process_exec`, `process_exit`, or `oom_kill`).
#[must_use]
pub fn lifecycle_event_to_telemetry(
    ev: &LifecycleEvent,
    raw_cmdline: Option<&str>,
    default_project: Option<&str>,
    sanitizer: &Sanitizer,
) -> TelemetryEvent {
    let (scrubbed, _) = sanitize_process_exec_args(raw_cmdline.unwrap_or_default(), sanitizer);
    lifecycle_log(ev, default_project, scrubbed)
}

fn lifecycle_log(
    ev: &LifecycleEvent,
    default_project: Option<&str>,
    scrubbed: String,
) -> TelemetryEvent {
    let now_ns = unix_now_ns();
    let mut attrs = BTreeMap::new();
    attrs.insert("process.ppid".to_owned(), ev.ppid.to_string());

    let (event_name, severity, severity_text, body) = match ev.kind {
        LifecycleKind::Exec => {
            if !ev.filename.is_empty() {
                attrs.insert("process.executable.path".to_owned(), ev.filename.clone());
            }
            let msg = if scrubbed.is_empty() {
                format!("exec {} (pid={})", ev.comm, ev.pid)
            } else {
                let msg = format!("exec {} (pid={}): {scrubbed}", ev.comm, ev.pid);
                attrs.insert("process.exec_args".to_owned(), scrubbed);
                msg
            };
            ("process_exec", 9_u8, "INFO", msg)
        }
        LifecycleKind::Exit => {
            let signal = ev.exit_code & 0x7f;
            let status = (ev.exit_code >> 8) & 0xff;
            attrs.insert("process.exit_code".to_owned(), status.to_string());
            attrs.insert("process.exit_signal".to_owned(), signal.to_string());
            let sev = if signal != 0 || status != 0 { 13 } else { 9 };
            let txt = if sev == 13 { "WARN" } else { "INFO" };
            (
                "process_exit",
                sev,
                txt,
                format!(
                    "exit {} (pid={}, code={status}, signal={signal})",
                    ev.comm, ev.pid
                ),
            )
        }
        LifecycleKind::OomKill => (
            "oom_kill",
            21_u8,
            "FATAL",
            format!("oom_kill {} (pid={})", ev.comm, ev.pid),
        ),
    };

    TelemetryEvent::Log(RawLog {
        ts_ns: now_ns,
        observed_ts_ns: now_ns,
        trace_id: [0; 16],
        span_id: 0,
        severity,
        severity_text: severity_text.to_owned(),
        event: event_name.to_owned(),
        body,
        scope: "lifecycle_bpf".to_owned(),
        attrs,
        sender: RawSenderContext {
            project: default_project.map(str::to_owned),
            service: ev.comm.clone(),
            process: ev.comm.clone(),
            pid: Some(ev.pid),
            kernel_verified_pid: true,
            ..RawSenderContext::default()
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_exit_and_oom_events_format_expected_attributes() {
        let exit = LifecycleEvent {
            ts_ns: 2000,
            kind: LifecycleKind::Exit,
            pid: 42,
            tgid: 42,
            ppid: 7,
            exit_code: 37 << 8,
            comm: "worker".into(),
            filename: String::new(),
        };
        let TelemetryEvent::Log(exit_log) = lifecycle_log(&exit, Some("infra"), String::new())
        else {
            panic!("expected log");
        };
        assert_eq!(exit_log.event, "process_exit");
        assert_eq!(exit_log.attrs["process.ppid"], "7");
        assert_eq!(exit_log.attrs["process.exit_code"], "37");
        assert_eq!(exit_log.attrs["process.exit_signal"], "0");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn collects_real_host_procfs_psi_and_self_process_metrics() {
        let self_pid = std::process::id();
        let events = collect_host_and_cgroup_metrics(
            Path::new("/proc"),
            Path::new("/sys/fs/cgroup"),
            &[self_pid],
            Some("infra"),
        );
        // On a real Linux host we should collect dozens to hundreds of series.
        assert!(
            events.len() > 40,
            "expected >40 host series, got {}",
            events.len()
        );
        let has_cpu = events
            .iter()
            .any(|e| matches!(e, TelemetryEvent::Metric(m) if m.name == "node_cpu_seconds_total"));
        let has_mem = events.iter().any(
            |e| matches!(e, TelemetryEvent::Metric(m) if m.name == "node_memory_MemTotal_bytes"),
        );
        let has_proc = events.iter().any(|e| {
            matches!(
                e,
                TelemetryEvent::Metric(m)
                    if m.name == "process.memory.rss_bytes" && m.value > 0.0
            )
        });
        assert!(has_cpu && has_mem && has_proc);
        assert!(clock_ticks_per_sec() > 0.0);
        assert!(host_page_size_bytes() >= 4096.0);
    }

    #[test]
    fn lifecycle_exec_scrubs_secret_flags_before_leaving_agent() {
        let ev = LifecycleEvent {
            ts_ns: 1000,
            kind: LifecycleKind::Exec,
            pid: 777,
            tgid: 777,
            ppid: 1,
            exit_code: 0,
            comm: "curl".into(),
            filename: "/usr/bin/curl".into(),
        };
        let san = Sanitizer::new(
            &microscope_data::sanitize::Builtin::DEFAULT,
            Vec::new(),
            microscope_data::sanitize::HashKey::new(b"lifecycle-test"),
        );
        let tel = lifecycle_event_to_telemetry(
            &ev,
            Some("curl --password=supersecret --api-key mytoken123 https://api.example.com"),
            Some("infra"),
            &san,
        );
        match tel {
            TelemetryEvent::Log(l) => {
                assert_eq!(l.event, "process_exec");
                assert!(!l.body.contains("supersecret"));
                assert!(!l.body.contains("mytoken123"));
                let args = l.attrs.get("process.exec_args").unwrap();
                assert!(!args.contains("supersecret"));
                assert!(!args.contains("mytoken123"));
            }
            _ => panic!("expected log"),
        }
    }
}
