//! OS-neutral profiler configuration and precision types shared across
//! Linux (`perf_event_open`) and macOS (`task_suspend2`) samplers.

/// How much of a stack copy a reader that fell behind keeps.
pub const SHORT_STACK_BYTES: u32 = 512;

/// OS-neutral sampling event kind mapped to platform-specific PMU/software
/// event selectors inside each OS backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleEventKind {
    Cycles,
    Instructions,
    BranchMisses,
    CacheMisses,
    PageFaults,
    MinorFaults,
    MajorFaults,
    Raw(u64),
}

impl SampleEventKind {
    /// Returns `true` for kernel software events (fault counters) rather than
    /// hardware PMU counters.
    #[must_use]
    pub const fn is_software(self) -> bool {
        matches!(
            self,
            Self::PageFaults | Self::MinorFaults | Self::MajorFaults
        )
    }
}

/// OS-neutral profiling source passed from the profiler session into the
/// platform sampling backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PerfSource {
    Clock {
        period: std::time::Duration,
    },
    Event {
        event: SampleEventKind,
        period: u64,
        freq: bool,
    },
    Breakpoint {
        address: u64,
        period: u64,
    },
    Mappings,
}

/// Which opportunistic hardware PMU counters to open alongside a recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwCounters {
    /// Open no hardware PMU counters (default for `--preset prod`).
    Off,

    /// Open only `cycles` and `instructions` (default for `--preset dev`),
    /// preserving IPC and effective clock without 6-counter PMU save/restore
    /// overhead or counter multiplexing on context switches.
    Basic,

    /// Open all six counters (`cycles`, `instructions`, `branches`,
    /// `branch-misses`, `cache-references`, `cache-misses`; default for `--preset max`).
    All,
}

/// Hardware `perf_event_attr.precise_ip` level (`1..=3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PreciseLevel {
    /// `precise_ip = 1`: constant skid.
    One,
    /// `precise_ip = 2`: requested zero skid.
    Two,
    /// `precise_ip = 3`: required zero skid (or zero-skid PEBS).
    Three,
}

impl PreciseLevel {
    #[must_use]
    pub const fn raw(self) -> u64 {
        match self {
            Self::One => 1,
            Self::Two => 2,
            Self::Three => 3,
        }
    }
}

/// Achieved sampling precision for a profile stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SamplingPrecision {
    /// Hardware PMU or generic software sampling with `precise_ip = 0` (skid possible).
    Imprecise,
    /// Software timer interrupt (`cpu-clock` / `task-clock`), not hardware stall attribution.
    SoftwareClock,
    /// Hardware precise sampling via `perf_event_attr.precise_ip` (`1..=3`).
    PreciseIp(PreciseLevel),
    /// AMD Instruction-Based Sampling (`ibs_op`) for cycles.
    AmdIbs,
    /// Exact instrumentation (e.g. hardware breakpoints or off-CPU waits).
    Exact,
}

impl SamplingPrecision {
    #[must_use]
    pub const fn as_setting(self) -> &'static str {
        match self {
            Self::Imprecise => "imprecise",
            Self::SoftwareClock => "software-clock",
            Self::PreciseIp(PreciseLevel::One) => "precise_ip=1",
            Self::PreciseIp(PreciseLevel::Two) => "precise_ip=2",
            Self::PreciseIp(PreciseLevel::Three) => "precise_ip=3",
            Self::AmdIbs => "amd-ibs",
            Self::Exact => "exact",
        }
    }

    #[must_use]
    pub fn parse_setting(value: &str) -> Option<Self> {
        match value.trim() {
            "imprecise" => Some(Self::Imprecise),
            "software-clock" => Some(Self::SoftwareClock),
            "precise_ip=1" => Some(Self::PreciseIp(PreciseLevel::One)),
            "precise_ip=2" => Some(Self::PreciseIp(PreciseLevel::Two)),
            "precise_ip=3" => Some(Self::PreciseIp(PreciseLevel::Three)),
            "amd-ibs" => Some(Self::AmdIbs),
            "exact" => Some(Self::Exact),
            _ => None,
        }
    }
}

impl std::fmt::Display for SamplingPrecision {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_setting())
    }
}

impl std::str::FromStr for SamplingPrecision {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_setting(s).ok_or(())
    }
}

impl SamplingPrecision {
    /// Whether samples name the instruction that raised the event, wherever the
    /// thread was once it was interrupted.
    #[must_use]
    pub const fn tags(self) -> bool {
        matches!(
            self,
            Self::AmdIbs | Self::PreciseIp(PreciseLevel::Two | PreciseLevel::Three)
        )
    }
}

/// Which moment the registers of a precise sample are from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RegistersAt {
    /// When the thread was interrupted: AMD IBS, and Intel PEBS before Ice Lake.
    #[default]
    Interrupt,

    /// When the instruction ran, which later PEBS records with it.
    Instruction,
}

/// Maximum CPU index supported in `CpuList` (matches Linux `CPU_SETSIZE`).
pub const MAX_CPU_INDEX: u32 = 1024;

/// A non-empty, sorted, deduplicated list of CPU indices.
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

        let max_cpu = MAX_CPU_INDEX;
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

#[must_use]
pub fn format_cpu_slice(cpus: &[u32]) -> String {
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

/// Snapshot of opportunistic hardware PMU / rusage counters collected alongside a recording.
#[derive(Debug, Clone, Default)]
pub struct PmuCounts {
    pub cycles: Option<u64>,
    pub instructions: Option<u64>,
    pub branches: Option<u64>,
    pub branch_misses: Option<u64>,
    pub cache_references: Option<u64>,
    pub cache_misses: Option<u64>,
    /// Target CPU time in nanoseconds from a software/rusage counter (available
    /// even on hosts or VMs without hardware PMU counters).
    pub task_clock_ns: Option<u64>,
    pub topdown: Option<TopDown>,
    pub topdown_note: Option<String>,
}

/// Loss and volume counters reported by a sampling session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counts {
    pub counted: u64,
    pub lost_samples: u64,
    pub lost_records: u64,
    pub untrusted: u64,
    pub shortened: u64,

    /// How long the program ran while it was sampled, or 0 if that was paused.
    pub program_ran: u64,
    /// How long each event had a counter in that time.
    pub events_ran: Vec<u64>,
    /// Conservative upper bound on unsampled kernel time (in the primary event's
    /// unit) when kernel sampling is off and the primary counter includes kernel
    /// time (Linux `cpu-clock`). Keeps software-clock hrtimer slip out of
    /// `[kernel, not sampled]`.
    pub unsampled_kernel_cap: Option<u64>,
}

/// Executable memory mapping of a profiled process.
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

#[must_use]
pub fn is_anonymous(mapping: &Mapped) -> bool {
    mapping.inode == 0 && (mapping.path == b"//anon" || mapping.path.starts_with(b"[anon:"))
}

#[must_use]
pub fn is_vdso(mmap: &super::perf_decode::Mmap<'_>) -> bool {
    mmap.executable && mmap.path == b"[vdso]"
}

#[must_use]
pub fn is_anonymous_code(mmap: &super::perf_decode::Mmap<'_>) -> bool {
    mmap.executable
        && (mmap.path.is_empty()
            || mmap.path == b"//anon"
            || mmap.path.starts_with(b"[anon:")
            || mmap.path.starts_with(b"/memfd:")
            || mmap.path.starts_with(b"memfd:"))
}

/// Cached namespace identity and start time of a profiled process, used to keep
/// reading `/tmp/perf-<pid>.map` and `jit-*.dump` cleanly after the target exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub own_pid: u32,
    pub began: std::time::SystemTime,
    pub same_mnt_ns: bool,
}

#[derive(Debug)]
pub enum MapError {
    Absent,
    Stale,
    Unreadable(std::io::Error),
}

impl std::fmt::Display for MapError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent => formatter.write_str("the process wrote none"),
            Self::Stale => formatter.write_str(
                "it was made before the process began, by an earlier process with its pid",
            ),
            Self::Unreadable(error) => write!(formatter, "it cannot be read: {error}"),
        }
    }
}

/// Filled and reusable sample blocks exchanged between a backend sampler and the processor.
#[derive(Debug, Default)]
pub struct Blocks {
    pub filled: Vec<super::sample_event::SampleBlock>,
    pub emptied: Vec<super::sample_event::SampleBlock>,
}
