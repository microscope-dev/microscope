//! Shared binary ABI structures, configuration flags, and per-syscall copy specifications.

use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

use super::super::ptrace::TraceOptions;
use crate::syscalls::captures::{self, CopyKind};
use crate::syscalls::specs::{self, Arg, Count, MemKind, Ret, Struct};
use crate::syscalls::stats::{self, BUCKETS};
use crate::syscalls::{Abi, ReadAt, SyscallId};

pub(super) const RECORD_CALL: u32 = 1;
pub(super) const RECORD_ENTRY: u32 = 2;
pub(super) const RECORD_SPAWN: u32 = 3;
pub(super) const RECORD_EXEC: u32 = 4;
pub(super) const RECORD_EXIT: u32 = 5;
pub(super) const RECORD_SIGNAL: u32 = 6;
pub(super) const RECORD_FILE: u32 = 7;
pub(super) const RECORD_STACK: u32 = 8;
pub(super) const RECORD_PY_STACK: u32 = 9;
pub(super) const RECORD_V8_STACK: u32 = 10;
pub(super) const RECORD_HANDOFF: u32 = 11;
pub(super) const RECORD_GO_STACK: u32 = 12;

const MAKES_RESULT: u8 = 1;
const MAKES_PAIR: u8 = 2;

pub(super) const CONFIG_STREAM: u32 = 1;
pub(super) const CONFIG_COUNT: u32 = 2;
pub(super) const CONFIG_FOLLOW: u32 = 4;
pub(super) const CONFIG_SKIP_UNSEEN: u32 = 8;
pub(super) const CONFIG_STACKS: u32 = 16;
pub(super) const CONFIG_STACK_COPY: u32 = 32;
pub(super) const CONFIG_GENERATION: u32 = 64;
pub(super) const CONFIG_EXCEPTIONS: u32 = 128;
pub(super) const CONFIG_CAP_STREAM: u32 = 256;
pub(super) const CONFIG_THREAD_STATS: u32 = 512;

pub(super) const CALL_EXIT_SKIPPED: u8 = 1;
pub(super) const CALL_PROCESS_EXITED: u8 = 8;
pub(super) const CALL_STACK_LOST: u8 = 32;
pub(super) const SIGNAL_INFO_LOST: u32 = 1;

pub(super) const SLOTS: u32 = 3072;
pub(super) const DIRTY_WORDS: usize = (SLOTS as usize) / 64;

const _: () = assert!(SLOTS <= 1 << 16, "statistics rows outgrow their u16");
const _: () = assert!(
    SLOTS.is_multiple_of(64),
    "SLOTS must divide evenly into 64-bit dirty words"
);

/// Wake userspace once a per-CPU ring reaches 1/4 capacity so events batch smoothly.
const WAKE_SHIFT: u32 = 2;

pub const DEFAULT_RING: u32 = 2 << 20;

pub const STACK_COPY_RING: u32 = 8 << 20;

pub const SMALLEST_RING: u32 = 256 << 10;

pub const CAPPED_BYTES: u32 = 16;

pub const CAPPED_ELEMENTS: u32 = 4;

pub const SAMPLED_EVERY: u32 = 16;

pub(super) const COUNTED_NS: u64 = 150;
pub(super) const STREAMED_NS: u64 = 220;
pub(super) const STACK_NS: u64 = 560;
pub(super) const COPIED_STACK_NS: u64 = 1_100;

pub(super) const fn per_call(flags: u32, shed: Shed) -> u64 {
    if flags & CONFIG_STREAM == 0 || shed.has(Shed::STREAM) {
        COUNTED_NS
    } else if shed.has(Shed::SAMPLED) {
        COUNTED_NS + STREAMED_NS / SAMPLED_EVERY as u64
    } else if shed.has(Shed::STACKS) || flags & CONFIG_STACKS == 0 {
        STREAMED_NS
    } else if flags & CONFIG_STACK_COPY != 0 {
        COPIED_STACK_NS
    } else {
        STACK_NS
    }
}

/// Progressive load-shedding flags (`STACKS` -> `STRINGS` -> `SAMPLED` -> `STREAM`) applied
/// to keep BPF overhead bounded under high syscall rates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Shed(pub u8);

impl Shed {
    pub const STACKS: Self = Self(1);

    pub const STRINGS: Self = Self(2);

    pub const SAMPLED: Self = Self(4);

    pub const STREAM: Self = Self(8);

    #[must_use]
    pub const fn has(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BpfOptions {
    pub count_only: bool,

    pub thread_stats: bool,

    pub stack_copy: bool,

    pub exceptions: Option<Exceptions>,

    pub streamed_per_second: Option<u32>,

    pub max_ring_bytes: Option<u32>,

    pub initial_go_layout: Option<crate::backend::linux::bpf::sampler::RawGoLayout>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exceptions {
    pub slow: std::time::Duration,
    pub per_second: u32,
    pub examples_per_minute: Option<u32>,
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RawArgCopy {
    pub kind: u8,
    pub when: u8,
    pub writes: u8,
    pub count: u8,
    pub count_arg: u8,
    pub pad: [u8; 3],
    pub size: u32,
    pub limit: u32,
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RawCallSpec {
    pub selected: u8,
    pub moves: u8,
    pub makes: u8,
    pub makes_arg: u8,
    pub forks: u8,
    pub execs: u8,
    pub stat: u16,
    pub ends: u8,
    pub waits: u8,
    pub pad: u16,
    pub args: [RawArgCopy; 6],
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RawConfig {
    pub slow_ns: u64,
    pub wake_mark: u64,
    pub flags: u32,
    pub elements: u32,
    pub sample: u32,
    pub rows: u32,
    pub cap: u32,
    pub examples: u32,
    pub session: u32,
    pub active: u32,
    pub single_tgid: u32,
    pub pad: u32,
}

impl RawConfig {
    pub(super) fn new(
        options: &TraceOptions,
        engine: BpfOptions,
        launch: bool,
        rows: u32,
        session: u32,
        ring_bytes: u32,
    ) -> Self {
        let mut flags = if engine.count_only {
            CONFIG_COUNT
        } else {
            CONFIG_COUNT | CONFIG_STREAM
        };

        if !engine.count_only || engine.thread_stats {
            flags |= CONFIG_THREAD_STATS;
        }

        if options.follow {
            flags |= CONFIG_FOLLOW;
        }

        if launch {
            flags |= CONFIG_SKIP_UNSEEN;
        }

        if options.stacks.is_some() {
            flags |= CONFIG_STACKS;
            if engine.stack_copy {
                flags |= CONFIG_STACK_COPY;
            }
        }

        let (slow_ns, mut cap, examples) = engine.exceptions.map_or((0, 0, 0), |exceptions| {
            flags |= CONFIG_EXCEPTIONS;
            (
                u64::try_from(exceptions.slow.as_nanos()).unwrap_or(u64::MAX),
                exceptions.per_second.max(1),
                exceptions.examples_per_minute.map_or(0, |most| most.max(1)),
            )
        });

        if let Some(most) = engine.streamed_per_second.filter(|_| !engine.count_only) {
            flags |= CONFIG_CAP_STREAM;
            cap = most.max(1);
        }

        Self {
            slow_ns,
            wake_mark: u64::from(ring_bytes >> WAKE_SHIFT),
            flags,
            elements: u32::try_from(options.limits.elements).unwrap_or(u32::MAX),
            sample: 0,
            rows,
            cap,
            examples,
            session,
            active: 0,
            single_tgid: 0,
            pad: 0,
        }
    }
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RawEntry {
    pub entered: u64,
    pub args: [u64; 6],
    pub nr: u32,
    pub tgid: u32,
    pub exec_tid: u32,
    pub abi: u8,
    pub flags: u8,
    pub stacked: u8,
    pub known: u8,
    pub capped: u8,
    pub launching: u8,
    pub pad: [u8; 2],
    pub session: u32,
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RawInFlightRecord {
    pub tid: u32,
    pub pad: u32,
    pub entry: RawEntry,
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RawRecord {
    pub kind: u32,
    pub size: u32,
    pub tid: u32,
    pub tgid: u32,
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RawCallRecord {
    pub header: RawRecord,
    pub entered: u64,
    pub exited: u64,
    pub ret: i64,
    pub args: [u64; 6],
    pub nr: u32,
    pub abi: u8,
    pub flags: u8,
    pub captures: u16,
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RawCaptureHeader {
    pub arg: u8,
    pub when: u8,
    pub state: u8,
    pub pad: u8,
    pub len: u32,
    pub wanted: u32,
    pub pad2: u32,
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RawSpawnRecord {
    pub header: RawRecord,
    pub time: u64,
    pub child: u32,
    pub child_tgid: u32,
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RawExecRecord {
    pub header: RawRecord,
    pub time: u64,
    pub pad: u32,
    pub len: u32,
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RawHandoffRecord {
    pub header: RawRecord,
    pub entered: u64,
    pub former: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RawExitRecord {
    pub header: RawRecord,
    pub time: u64,
    pub code: i32,
    pub last: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct RawSignalRecord {
    pub header: RawRecord,
    pub time: u64,
    pub signal: i32,
    pub flags: u32,
    pub info: [u8; 48],
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RawFileRecord {
    pub header: RawRecord,
    pub fd: i32,
    pub mode: u32,
    pub ino: u64,
    pub magic: u64,
    pub rdev: u32,
    pub len: u32,
    pub cloexec: u32,
    pub pad: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct RawStackRecord {
    pub header: RawRecord,
    pub frames: u32,
    pub copied: u32,
    pub entered: u64,
    pub interpreted: u32,
    pub pad: u32,
    pub regs: [u64; 17],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct RawStatValue {
    pub calls: u64,
    pub errors: u64,
    pub timed: u64,
    pub total_ns: u64,
    pub min_ns: u64,
    pub max_ns: u64,
    pub bytes: u64,
    pub log2_ns: [u64; BUCKETS],
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RawStatKey {
    pub tid: u32,
    pub tgid: u32,
    pub row: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
pub struct RawErrnoKey {
    pub tid: u32,
    pub tgid: u32,
    pub slot: u32,
    pub err: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout)]
pub struct RawDirtyHalf {
    pub words: [u64; DIRTY_WORDS],
}

pub(super) type Bytes<const N: usize> = [u8; N];
pub(super) const SPEC_BYTES: usize = size_of::<RawCallSpec>();
pub(super) const STAT_BYTES: usize = size_of::<RawStatValue>();
pub(super) const STAT_KEY_BYTES: usize = size_of::<RawStatKey>();
pub(super) const ERRNO_KEY_BYTES: usize = size_of::<RawErrnoKey>();
pub(super) const CONFIG_BYTES: usize = size_of::<RawConfig>();
pub(super) const DIRTY_BYTES: usize = size_of::<RawDirtyHalf>();

pub(super) const fn abi_of(code: u8) -> Option<Abi> {
    match code {
        0 => Some(Abi::X86_64),
        1 => Some(Abi::X86_32),
        2 => Some(Abi::X32),
        _ => None,
    }
}

#[must_use]
pub const fn errno_slot(call: SyscallId) -> u32 {
    let abi = match call.abi {
        Abi::X86_64 => 0,
        Abi::X86_32 => 1,
        Abi::X32 => 2,
        Abi::DarwinBsd | Abi::DarwinMach => 3,
    };

    abi << 10 | (call.number & 1023)
}

pub(super) fn call_of(slot: u32) -> Option<SyscallId> {
    let abi = abi_of(u8::try_from(slot >> 10).ok()?)?;
    Some(SyscallId::new(abi, slot & 1023))
}

#[must_use]
pub fn call_spec(call: SyscallId, options: &TraceOptions) -> RawCallSpec {
    let mut spec = RawCallSpec {
        selected: 1,
        moves: u8::from(stats::moves(call)),
        forks: u8::from(matches!(
            call.name(),
            Some("clone" | "clone3" | "fork" | "vfork")
        )),
        execs: u8::from(matches!(call.name(), Some("execve" | "execveat"))),
        ends: u8::from(matches!(call.name(), Some("exit" | "exit_group"))),
        waits: waits(call),
        ..RawCallSpec::default()
    };

    if let Some(described) = specs::spec(call) {
        if described.ret == Ret::Fd {
            spec.makes = MAKES_RESULT;
        }

        let pair = described.args.iter().position(|arg| {
            matches!(
                arg,
                Arg::Mem {
                    kind: MemKind::Struct(Struct::Fds2),
                    ..
                }
            )
        });
        if let Some(arg) = pair.and_then(|arg| u8::try_from(arg).ok()) {
            spec.makes = MAKES_PAIR;
            spec.makes_arg = arg;
        }
    }

    for copy in captures::copies(call, options.limits, options.verbose) {
        let (count, count_arg) = match copy.count {
            Count::One => (0, 0),
            Count::Arg(n) => (1, n),
            Count::Return => (2, 0),
            Count::PointedBy(n) => (3, n),
        };

        #[expect(
            clippy::indexing_slicing,
            reason = "specs::parse rejects a seventh argument, so copies name arguments 0 to 5"
        )]
        let slot = &mut spec.args[usize::from(copy.arg)];
        *slot = RawArgCopy {
            kind: match copy.kind {
                CopyKind::Path => 1,
                CopyKind::String => 2,
                CopyKind::Strings => 3,
                CopyKind::StringsCounted => 4,
                CopyKind::Bytes => 5,
                CopyKind::Iovec => 6,
                CopyKind::Sockaddr => 7,
                CopyKind::Struct => 8,
                CopyKind::FdSet => 9,
            },
            when: u8::from(copy.when == ReadAt::Exit || !reads_at_entry(call)),
            writes: u8::from(copy.writes),
            count,
            count_arg,
            pad: [0; 3],
            size: copy.size,
            limit: copy.limit,
        };
    }

    spec
}

fn reads_at_entry(call: SyscallId) -> bool {
    matches!(call.name(), Some("execve" | "execveat" | "rseq"))
}

fn waits(call: SyscallId) -> u8 {
    const WAITS: u8 = 1;
    const WAITS_BY_FUTEX_OP: u8 = 2;
    match call.name() {
        Some("futex" | "futex_time64") => WAITS_BY_FUTEX_OP,
        Some(
            "read"
            | "readv"
            | "pread64"
            | "preadv"
            | "preadv2"
            | "recvfrom"
            | "recvmsg"
            | "recvmmsg"
            | "recvmmsg_time64"
            | "accept"
            | "accept4"
            | "connect"
            | "poll"
            | "ppoll"
            | "ppoll_time64"
            | "select"
            | "_newselect"
            | "pselect6"
            | "pselect6_time64"
            | "epoll_wait"
            | "epoll_pwait"
            | "epoll_pwait2"
            | "nanosleep"
            | "clock_nanosleep"
            | "clock_nanosleep_time64"
            | "wait4"
            | "waitid"
            | "waitpid"
            | "pause"
            | "sigsuspend"
            | "rt_sigsuspend"
            | "rt_sigtimedwait"
            | "rt_sigtimedwait_time64"
            | "futex_wait"
            | "futex_waitv"
            | "semop"
            | "semtimedop"
            | "semtimedop_time64"
            | "msgrcv"
            | "mq_timedreceive"
            | "mq_timedreceive_time64"
            | "io_getevents"
            | "io_pgetevents"
            | "io_pgetevents_time64"
            | "flock",
        ) => WAITS,
        _ => 0,
    }
}
