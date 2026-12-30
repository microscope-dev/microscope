//! OS-neutral DTOs and error types shared across host backends (`backend::linux`
//! and `backend::macos`).

use crate::target::perf_types::{CpuList, PerfSource as Source};

/// Sampling configuration passed into `backend::perf::Events` and `backend::perf::launch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventOptions {
    pub source: Source,

    /// Optional additional sampling sources multiplexed into the same per-CPU
    /// rings (indexed 1, 2, ... in recorded `sample_events`).
    pub extra_sources: Vec<Source>,

    pub stack_bytes: u32,

    /// Whether a BPF program copies the stacks, so that perf need not.
    pub bpf_stacks: bool,

    pub kernel: bool,

    pub ring_pages: usize,

    pub switches: bool,
}

/// Target launch options shared by `backend::perf::launch` across platforms.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchOptions {
    pub no_address_randomization: bool,

    pub syscall_filter: Option<crate::target::syscall_types::SyscallLaunchFilter>,

    pub cpus: Option<CpuList>,
}

/// Pause reasons held against a live sampling session (`Events::hold`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    Snapshot,
    Behind,
    Ended,
    Budget,
}

impl Hold {
    #[must_use]
    pub(crate) const fn bit(self) -> u32 {
        1_u32 << (self as u8)
    }
}

/// Errors opening or attaching live sampling events on a host OS backend.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(
        "the kernel does not let this user sample the program (perf_event_paranoid is {paranoid}): {error}\n  \
         Grant profiling capabilities once:\n    \
         {}\n  \
         Add cap_sys_ptrace if attaching to another user's process or using --snapshots.\n  \
         Or lower kernel.perf_event_paranoid, or run in a unit with AmbientCapabilities=CAP_BPF CAP_PERFMON.",
        crate::backend::syscall_engines::bpf::setcap_command()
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

    #[error("{0}")]
    Unsupported(&'static str),

    #[error("{0}")]
    AccessDenied(String),
}

/// Errors launching a target under live sampling (`backend::perf::launch`).
#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error("starting the program failed: {0}")]
    Spawn(#[from] std::io::Error),

    #[error(transparent)]
    Events(OpenError),

    #[error("{0}")]
    Held(String),
}

/// Parsed `/proc/<pid>/task/<tid>/syscall` snapshot of a thread blocked in a syscall.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asleep {
    pub number: u32,
    pub args: [u64; 6],
    pub stack_pointer: u64,
    pub instruction: u64,
    pub(crate) record: Vec<u8>,
}

impl Asleep {
    #[must_use]
    pub fn from_record(record: &[u8]) -> Option<Self> {
        let fields: Vec<&[u8]> = record.trim_ascii().split(|byte| *byte == b' ').collect();
        let [number, arguments @ .., stack_pointer, instruction] = fields.as_slice() else {
            return None;
        };
        let decimal = |bytes: &[u8]| -> Option<u64> {
            if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
                return None;
            }
            std::str::from_utf8(bytes).ok()?.parse().ok()
        };
        let hex = |field: &[u8]| -> Option<u64> {
            let digits = field.strip_prefix(b"0x")?;
            (!digits.is_empty() && digits.iter().all(u8::is_ascii_hexdigit))
                .then(|| u64::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok())
                .flatten()
        };
        let number = u32::try_from(decimal(number)?).ok()?;
        if arguments.len() != 6 {
            return None;
        }
        let mut args = [0_u64; 6];
        for (slot, field) in args.iter_mut().zip(arguments) {
            *slot = hex(field)?;
        }
        Some(Self {
            number,
            args,
            stack_pointer: hex(stack_pointer)?,
            instruction: hex(instruction)?,
            record: record.to_vec(),
        })
    }
}
