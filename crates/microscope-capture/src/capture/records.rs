//! Native-endian Struct-of-Arrays (`SoA`) capture record types and table views.

use super::table::define_soa_table;

pub use crate::image::NONE;
pub use microscope_primitives::{Truncation, role_number, role_of};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u32)]
pub enum CaptureTable {
    Strings = 1,
    Settings = 2,
    Modules = 3,
    Processes = 4,
    Threads = 5,
    Mappings = 6,
    Frames = 7,
    Stacks = 8,
    Samples = 9,
    SampleRanges = 10,
    FrameSymbols = 11,
    Lines = 12,
    Functions = 13,
    Accounting = 14,
    OffCpu = 15,
    OffCpuRanges = 16,
    Sites = 17,
    Zones = 18,
    ZoneRanges = 19,
    Plots = 20,
    Markers = 21,
    Tasks = 22,
    TaskWaits = 23,
    Gaps = 24,
    Syscalls = 25,
    SyscallBlobs = 26,
    SyscallNotes = 27,
    SyscallStats = 28,
    SyscallErrnos = 29,
}

impl CaptureTable {
    pub const ALL: [Self; 29] = [
        Self::Strings,
        Self::Settings,
        Self::Modules,
        Self::Processes,
        Self::Threads,
        Self::Mappings,
        Self::Frames,
        Self::Stacks,
        Self::Samples,
        Self::SampleRanges,
        Self::FrameSymbols,
        Self::Lines,
        Self::Functions,
        Self::Accounting,
        Self::OffCpu,
        Self::OffCpuRanges,
        Self::Sites,
        Self::Zones,
        Self::ZoneRanges,
        Self::Plots,
        Self::Markers,
        Self::Tasks,
        Self::TaskWaits,
        Self::Gaps,
        Self::Syscalls,
        Self::SyscallBlobs,
        Self::SyscallNotes,
        Self::SyscallStats,
        Self::SyscallErrnos,
    ];

    pub const COUNT: usize = Self::ALL.len();

    #[must_use]
    pub const fn index(self) -> usize {
        self as usize - 1
    }

    #[must_use]
    pub fn from_number(number: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| *kind as u32 == number)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum FrameKind {
    Native = 0,
    Truncated = 1,
    TaskRoot = 2,
    Runtime = 3,
    Awaited = 4,
    Interpreted = 5,
    Kernel = 6,
}

impl FrameKind {
    #[must_use]
    pub const fn from_number(number: u8) -> Option<Self> {
        match number {
            0 => Some(Self::Native),
            1 => Some(Self::Truncated),
            2 => Some(Self::TaskRoot),
            3 => Some(Self::Runtime),
            4 => Some(Self::Awaited),
            5 => Some(Self::Interpreted),
            6 => Some(Self::Kernel),
            _ => None,
        }
    }

    #[must_use]
    pub const fn named(self) -> bool {
        matches!(self, Self::Awaited | Self::Interpreted | Self::Kernel)
    }
}

pub const OFF_CPU_BEGAN_UNSEEN: u8 = 1;
pub const OFF_CPU_ENDED_UNSEEN: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u32)]
pub enum AccountKind {
    LostSamples = 1,
    LostRecords = 30,
    Throttles = 2,
    Truncated = 1000,
    Malformed = 3,
    StackBytes = 7,
    LateRecords = 11,
    Repeats = 12,
    Counted = 13,
    RecorderCpu = 14,
    RecorderLoading = 15,
    SnapshotPause = 16,
    Snapshots = 17,
    SnapshotFailures = 18,
    TaskSamples = 19,
    ProbeEvents = 20,
    ProbeOverwritten = 21,
    ProbeNoRing = 22,
    ProbeInterrupted = 23,
    ProbeMalformed = 24,
    SnapshotChanged = 25,
    LiveSnapshots = 26,
    LiveRead = 31,
    SyscallsLost = 27,
    SyscallsUnseen = 36,
    SyscallsCapped = 37,
    SyscallsOverflowed = 38,
    InterpretedLost = 28,
    RecorderSetup = 29,
    ShortenedStacks = 32,
    ProbesUnread = 33,
    ProbesRead = 34,
    OffCpuLost = 35,
    RaisedSamples = 43,
    KeptSamples = 44,
    SampledCpu = 45,
    SyscallsSkipped = 46,
}

pub const ZONE_BEGAN_UNSEEN: u32 = 1;
pub const ZONE_ENDED_UNSEEN: u32 = 2;
pub const ZONE_MISMATCHED: u32 = 4;
pub const ZONE_LOST_WITHIN: u32 = 8;
pub const ZONE_FLAGS: u32 =
    ZONE_BEGAN_UNSEEN | ZONE_ENDED_UNSEEN | ZONE_MISMATCHED | ZONE_LOST_WITHIN;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MarkerKind {
    Budget = 1,
    TaskSnapshot = 2,
    Message = 3,
    Frame = 4,
    Trigger = 5,
    Probes = 6,
}

impl MarkerKind {
    #[must_use]
    pub const fn from_number(number: u8) -> Option<Self> {
        match number {
            1 => Some(Self::Budget),
            2 => Some(Self::TaskSnapshot),
            3 => Some(Self::Message),
            4 => Some(Self::Frame),
            5 => Some(Self::Trigger),
            6 => Some(Self::Probes),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum GapReason {
    TaskSnapshot = 2,
    Behind = 3,
}

impl GapReason {
    #[must_use]
    pub const fn from_number(number: u8) -> Option<Self> {
        match number {
            2 => Some(Self::TaskSnapshot),
            3 => Some(Self::Behind),
            _ => None,
        }
    }
}

/// Sentinel timestamp (`i64::MIN`) for missing syscall entry or exit times.
pub const UNSEEN: i64 = i64::MIN;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CallOutcome {
    Returned = 0,
    Failed = 1,
    Unfinished = 2,
    ProcessExited = 3,
    Unavailable = 4,
}

impl CallOutcome {
    #[must_use]
    pub const fn from_number(number: u8) -> Option<Self> {
        Some(match number {
            0 => Self::Returned,
            1 => Self::Failed,
            2 => Self::Unfinished,
            3 => Self::ProcessExited,
            4 => Self::Unavailable,
            _ => return None,
        })
    }
}

pub mod note_flags {
    pub const SIGNAL_CODE: u8 = 1;
    pub const SIGNAL_SENDER: u8 = 2;
    pub const SPAWN_THREAD: u8 = 1;
    pub const FD_CLOEXEC: u8 = 1;
    pub const FD_MADE: u8 = 2;
    pub const FD_DEVICE: u8 = 4;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum NoteKind {
    Signal = 1,
    Spawn = 2,
    Exec = 3,
    Exit = 4,
    ThreadExit = 5,
    Descriptor = 6,
    Lost = 7,
}

impl NoteKind {
    #[must_use]
    pub const fn from_number(number: u8) -> Option<Self> {
        Some(match number {
            1 => Self::Signal,
            2 => Self::Spawn,
            3 => Self::Exec,
            4 => Self::Exit,
            5 => Self::ThreadExit,
            6 => Self::Descriptor,
            7 => Self::Lost,
            _ => return None,
        })
    }
}

define_soa_table! {
    pub struct Setting / SettingsTable / SettingsView {
        key: u32,
        value: u32,
    }
}

define_soa_table! {
    pub struct Module / ModulesTable / ModulesView {
        path: u32,
        build_id: u32,
        digest: [u8; 16],
        size: u64,
    }
}

define_soa_table! {
    pub struct Process / ProcessesTable / ProcessesView {
        pid: u32,
        name: u32,
        start: i64,
        end: i64,
    }
}

define_soa_table! {
    pub struct Thread / ThreadsTable / ThreadsView {
        process: u32,
        tid: u32,
        name: u32,
        start: i64,
        end: i64,
    }
}

define_soa_table! {
    pub struct Mapping / MappingsTable / MappingsView {
        process: u32,
        module: u32,
        start: u64,
        end: u64,
        file_offset: u64,
        bias: u64,
        time: i64,
    }
}

define_soa_table! {
    /// A single unwound frame.
    ///
    /// `address` holds a code address for native frames, a `u32` string-pool offset
    /// when `FrameKind::named` is true (`Awaited`, `Interpreted`, `Kernel`), or a
    /// `Truncation` code when `kind == FrameKind::Truncated`.
    pub struct Frame / FramesTable / FramesView {
        address: u64,
        module: u32,
        kind: u8,
        role: u8,
    }
}

define_soa_table! {
    pub struct Stack / StacksTable / StacksView {
        parent: u32,
        frame: u32,
    }
}

define_soa_table! {
    pub struct Sample / SamplesTable / SamplesView {
        time: i64,
        weight: u64,
        stack: u32,
        task: u32,
    }
}

define_soa_table! {
    pub struct OffCpu / OffCpuTable / OffCpuView {
        time: i64,
        duration: u64,
        preempted: u8,
        flags: u8,
    }
}

define_soa_table! {
    pub struct ThreadRange / ThreadRangesTable / ThreadRangesView {
        thread: u32,
        start: u32,
        count: u32,
    }
}

define_soa_table! {
    pub struct Range / RangesTable / RangesView {
        start: u32,
        count: u32,
    }
}

define_soa_table! {
    pub struct Line / LinesTable / LinesView {
        function: u32,
        file: u32,
        number: u32,
        column: u32,
    }
}

define_soa_table! {
    pub struct Function / FunctionsTable / FunctionsView {
        name: u32,
        module: u32,
        file: u32,
        line: u32,
        role: u8,
    }
}

define_soa_table! {
    pub struct Account / AccountingTable / AccountingView {
        kind: u32,
        value: u64,
    }
}

define_soa_table! {
    pub struct Site / SitesTable / SitesView {
        name: u32,
        file: u32,
        line: u32,
        module: u32,
        kind: u8,
    }
}

define_soa_table! {
    pub struct Zone / ZonesTable / ZonesView {
        start: i64,
        end: i64,
        site: u32,
        flags: u32,
        value: u32,
    }
}

define_soa_table! {
    pub struct ZoneRange / ZoneRangesTable / ZoneRangesView {
        thread: u32,
        depth: u32,
        start: u32,
        count: u32,
    }
}

define_soa_table! {
    pub struct Plot / PlotsTable / PlotsView {
        time: i64,
        value: u64,
        site: u32,
        thread: u32,
    }
}

define_soa_table! {
    pub struct Marker / MarkersTable / MarkersView {
        time: i64,
        thread: u32,
        site: u32,
        text: u32,
        kind: u8,
    }
}

define_soa_table! {
    pub struct Gap / GapsTable / GapsView {
        start: i64,
        end: i64,
        reason: u8,
    }
}

define_soa_table! {
    pub struct Task / TasksTable / TasksView {
        runtime: u32,
        number: u64,
        root: u32,
        labels: u32,
        first_seen: i64,
        last_seen: i64,
    }
}

define_soa_table! {
    pub struct TaskWait / TaskWaitsTable / TaskWaitsView {
        time: i64,
        weight: u64,
        task: u32,
        stack: u32,
        state: u32,
    }
}

define_soa_table! {
    pub struct Syscall / SyscallsTable / SyscallsView {
        entered: i64,
        exited: i64,
        ret: i64,
        args: [u64; 6],
        thread: u32,
        number: u32,
        stack: u32,
        captures: u32,
        captures_len: u32,
        abi: u8,
        outcome: u8,
        flags: u8,
    }
}

define_soa_table! {
    pub struct SyscallNote / SyscallNotesTable / SyscallNotesView {
        time: i64,
        value: i64,
        extra: u64,
        thread: u32,
        process: u32,
        text: u32,
        stack: u32,
        blob: u32,
        blob_len: u32,
        calls: u32,
        kind: u8,
        flags: u8,
    }
}

define_soa_table! {
    pub struct SyscallStat / SyscallStatsTable / SyscallStatsView {
        calls: u64,
        errors: u64,
        timed: u64,
        total_ns: u64,
        min_ns: u64,
        max_ns: u64,
        bytes: u64,
        log2_ns: [u64; crate::syscalls::stats::BUCKETS],
        process: u32,
        thread: u32,
        number: u32,
        errnos: u32,
        errno_count: u32,
        abi: u8,
    }
}

define_soa_table! {
    pub struct SyscallErrno / SyscallErrnosTable / SyscallErrnosView {
        count: u64,
        errno: u16,
    }
}

impl Syscall {
    #[must_use]
    pub const fn zeroed() -> Self {
        Self {
            entered: 0,
            exited: 0,
            ret: 0,
            args: [0; 6],
            thread: 0,
            number: 0,
            stack: 0,
            captures: 0,
            captures_len: 0,
            abi: 0,
            outcome: 0,
            flags: 0,
        }
    }
}

/// Zero-copy view of one recorded syscall argument capture inside `Capture::syscall_blobs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureRef<'a> {
    pub arg: u8,
    pub when: crate::syscalls::ReadAt,
    pub state: crate::syscalls::CaptureState,
    pub bytes: &'a [u8],
}

/// Streaming zero-copy iterator over serialized syscall argument captures.
#[derive(Debug, Clone)]
pub struct CaptureIter<'a> {
    bytes: &'a [u8],
}

impl<'a> Iterator for CaptureIter<'a> {
    type Item = Option<CaptureRef<'a>>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        use crate::syscalls::{CaptureState, ReadAt};
        if self.bytes.is_empty() {
            return None;
        }
        let Some((fields, rest)) = self.bytes.split_first_chunk::<4>() else {
            self.bytes = &[];
            return Some(None);
        };
        let Some((wanted, rest)) = rest.split_first_chunk::<4>() else {
            self.bytes = &[];
            return Some(None);
        };
        let Some((len, rest)) = rest.split_first_chunk::<4>() else {
            self.bytes = &[];
            return Some(None);
        };
        let [arg, when, state, _] = *fields;
        let len = u32::from_le_bytes(*len) as usize;
        let Some((held, rest)) = rest.split_at_checked(len) else {
            self.bytes = &[];
            return Some(None);
        };
        let state = match state {
            0 => CaptureState::Complete,
            1 => CaptureState::Truncated {
                wanted: u32::from_le_bytes(*wanted),
            },
            2 => CaptureState::Unreadable,
            3 => CaptureState::NotRequested,
            _ => {
                self.bytes = &[];
                return Some(None);
            }
        };
        let when = match when {
            0 => ReadAt::Entry,
            1 => ReadAt::Exit,
            _ => {
                self.bytes = &[];
                return Some(None);
            }
        };
        self.bytes = rest;
        Some(Some(CaptureRef {
            arg,
            when,
            state,
            bytes: held,
        }))
    }
}

#[must_use]
pub const fn captures_iter(bytes: &[u8]) -> CaptureIter<'_> {
    CaptureIter { bytes }
}

#[must_use]
pub fn captures(bytes: &[u8]) -> Option<Vec<crate::syscalls::Capture>> {
    let mut captures = Vec::new();
    for item in captures_iter(bytes) {
        let cap = item?;
        captures.push(crate::syscalls::Capture {
            arg: cap.arg,
            when: cap.when,
            state: cap.state,
            bytes: cap.bytes.into(),
        });
    }
    Some(captures)
}
