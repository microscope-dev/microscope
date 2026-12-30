//! Self-describing, checksummed columnar object container (`USCOPEOB` v2) used
//! for local capture files, upload posts, and WAL batches.

pub mod codec;
pub(crate) mod columnar;
pub mod tables;
pub mod telemetry;
#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};
use twox_hash::XxHash3_64;
use zerocopy::little_endian::{I64, U16, U32, U64};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

pub use codec::{
    Codec, Coding, DecodeBudget, GroupEntry, PageEntry, PageReader, SectionHeader, SectionReader,
    SectionWriter,
};
pub use tables::{
    CheckedSymbols, ChunkData, ChunkMerger, ChunkRow, DimensionRow, FlameBundle, SanitizerCountRow,
    SharedStringIndex, SharedSymbols, StringDecodeMap, StringEncodeMap, TABLE_VERSION,
    decode_event_bundle, decode_event_bundle_budgeted, decode_event_bundle_lent,
    decode_event_bundle_lent_with_str_map, decode_flame_bundle, decode_flame_tables,
    decode_flame_tables_budgeted, decode_tables, decode_tables_budgeted, encode_event_bundle,
    encode_event_bundle_with_index, encode_tables, merge_chunks, round_capture_times,
    shift_capture_times, verify_chunk_decode_budget,
};
pub use telemetry::{
    LogRecord, LogsChunk, MAX_ATTR_VALUE_BYTES, MAX_ATTRS_PER_RECORD, MAX_LOG_BODY_BYTES,
    MAX_POST_BYTES, MetricHistogramRecord, MetricPointRecord, MetricSeriesRecord, MetricsChunk,
    MultipartPart, SpanEventRecord, SpanLinkRecord, SpanRecord, TelemetryMeta, TracesChunk,
    TruncationCounts, compute_series_hash, decode_logs_sections, decode_logs_sections_budgeted,
    decode_metrics_sections, decode_metrics_sections_budgeted, decode_traces_sections,
    decode_traces_sections_budgeted, encode_logs_sections, encode_metrics_sections,
    encode_multipart_post, encode_traces_sections,
};

pub const OBJECT_MAGIC: [u8; 8] = *b"USCOPEOB";
pub const PART_LIST_MAGIC: [u8; 8] = *b"USCOPEPL";
pub const TRAILER_MAGIC: [u8; 8] = *b"USCOPEOE";
pub const CHECKPOINT_MAGIC: [u8; 8] = *b"USCOPEOC";
pub const OBJECT_VERSION: u32 = 2;

pub const OBJECT_HEADER_LEN: usize = 48;
pub const SECTION_HEADER_LEN: usize = 24;
pub const PAGE_ENTRY_LEN: usize = 28;
pub const GROUP_ENTRY_LEN: usize = 8;
pub const SECTION_CHECKSUM_LEN: usize = 8;
pub const PART_LIST_HEADER_LEN: usize = 16;
pub const PART_ENTRY_LEN: usize = 64;
pub const SECTION_ENTRY_LEN: usize = 40;
pub const TRAILER_LEN: usize = 40;

pub const MAX_OBJECT_BYTES: usize = 256 << 20;
pub const MAX_PARTS: usize = 16_384;
pub const MAX_SECTIONS: usize = 65_536;
pub const MAX_PAGES: usize = 4_096;
pub const MAX_GROUPS: usize = 4_096;
pub const MAX_COLUMNS: usize = 16_384;
pub const MAX_ROWS_PER_PAGE: usize = 262_144;
pub const MAX_TOTAL_ROWS: usize = 64_000_000;
pub const MAX_PAGE_RAW_BYTES: usize = 32 << 20;
pub const MAX_PART_LIST_RAW_BYTES: usize = 32 << 20;
pub const MAX_DECOMPRESSED_OBJECT_BYTES: usize = 256 << 20;

pub const DEFAULT_ZSTD_LEVEL: i32 = 3;
pub const DEFAULT_PAGE_ROWS: usize = 131_072;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ObjectError {
    #[error("object is truncated")]
    Truncated,

    #[error("bad magic bytes")]
    BadMagic,

    #[error("unsupported object version {0}")]
    UnsupportedVersion(u32),

    #[error("unknown {what}: {value}")]
    UnknownValue { what: &'static str, value: u64 },

    #[error("checksum mismatch for {what}")]
    Checksum { what: &'static str },

    #[error("reserved field is non-zero in {0}")]
    NonZeroReserved(&'static str),

    #[error("limit exceeded: {0}")]
    Limit(&'static str),

    /// The caller's decode budget ran out. The object may be fine; a larger
    /// budget or a narrower read can still decode it.
    #[error("object exceeds the decode budget")]
    OverBudget,

    #[error("organization mismatch: expected {expected}, found {found}")]
    OrgMismatch { expected: u64, found: u64 },

    #[error("project mismatch: expected {expected}, found {found}")]
    ProjectMismatch { expected: u64, found: u64 },

    #[error("invalid layout: {0}")]
    Layout(String),

    #[error("compression error: {0}")]
    Compression(String),

    #[error("invalid capture: {0}")]
    Capture(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum ObjectKind {
    Post = 1,
    WriteAhead = 2,
    Capture = 5,
}

impl ObjectKind {
    #[must_use]
    pub const fn from_number(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Post),
            2 => Some(Self::WriteAhead),
            5 => Some(Self::Capture),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum ObjectLevel {
    None = 0,
}

impl ObjectLevel {
    #[must_use]
    pub const fn from_number(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::None),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum Signal {
    Profile = 1,
    Metrics = 2,
    Logs = 3,
    Traces = 4,
}

impl Signal {
    #[must_use]
    pub const fn from_number(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Profile),
            2 => Some(Self::Metrics),
            3 => Some(Self::Logs),
            4 => Some(Self::Traces),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Profile => "profile",
            Self::Metrics => "metrics",
            Self::Logs => "logs",
            Self::Traces => "traces",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum PartKind {
    Chunks = 1,
}

impl PartKind {
    #[must_use]
    pub const fn from_number(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Chunks),
            _ => None,
        }
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[repr(u8)]
pub enum TimeUnit {
    #[default]
    Ns = 0,
    Us = 3,
    Ms = 6,
}

impl TimeUnit {
    #[must_use]
    pub const fn from_number(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Ns),
            3 => Some(Self::Us),
            6 => Some(Self::Ms),
            _ => None,
        }
    }

    #[must_use]
    pub const fn nanos(self) -> i64 {
        match self {
            Self::Ns => 1,
            Self::Us => 1_000,
            Self::Ms => 1_000_000,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ns => "1ns",
            Self::Us => "1us",
            Self::Ms => "1ms",
        }
    }

    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim() {
            "1ns" | "ns" => Some(Self::Ns),
            "1us" | "1µs" | "us" | "µs" => Some(Self::Us),
            "1ms" | "ms" => Some(Self::Ms),
            _ => None,
        }
    }

    #[must_use]
    pub const fn to_units(self, nanos: i64) -> i64 {
        nanos.div_euclid(self.nanos())
    }

    #[must_use]
    pub const fn to_nanos(self, units: i64) -> i64 {
        units.saturating_mul(self.nanos())
    }

    #[must_use]
    pub const fn round_down(self, nanos: i64) -> i64 {
        let unit = self.nanos();
        nanos.div_euclid(unit).saturating_mul(unit)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u16)]
pub enum SectionKind {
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
    Chunk = 30,
    Dimensions = 31,
    SanitizerCounts = 32,
    LogStrings = 40,
    Logs = 41,
    LogAttrs = 42,
    LogChunkMeta = 43,
    SpanStrings = 50,
    Spans = 51,
    SpanAttrs = 52,
    SpanEvents = 53,
    SpanLinks = 54,
    SpanChunkMeta = 55,
    MetricStrings = 60,
    MetricSeries = 61,
    MetricPoints = 62,
    MetricHistograms = 63,
    MetricChunkMeta = 64,
    WalBatch = 91,
}

impl SectionKind {
    #[must_use]
    pub const fn from_number(value: u16) -> Option<Self> {
        match value {
            1 => Some(Self::Strings),
            2 => Some(Self::Settings),
            3 => Some(Self::Modules),
            4 => Some(Self::Processes),
            5 => Some(Self::Threads),
            6 => Some(Self::Mappings),
            7 => Some(Self::Frames),
            8 => Some(Self::Stacks),
            9 => Some(Self::Samples),
            10 => Some(Self::SampleRanges),
            11 => Some(Self::FrameSymbols),
            12 => Some(Self::Lines),
            13 => Some(Self::Functions),
            14 => Some(Self::Accounting),
            15 => Some(Self::OffCpu),
            16 => Some(Self::OffCpuRanges),
            17 => Some(Self::Sites),
            18 => Some(Self::Zones),
            19 => Some(Self::ZoneRanges),
            20 => Some(Self::Plots),
            21 => Some(Self::Markers),
            22 => Some(Self::Tasks),
            23 => Some(Self::TaskWaits),
            24 => Some(Self::Gaps),
            25 => Some(Self::Syscalls),
            26 => Some(Self::SyscallBlobs),
            27 => Some(Self::SyscallNotes),
            28 => Some(Self::SyscallStats),
            29 => Some(Self::SyscallErrnos),
            30 => Some(Self::Chunk),
            31 => Some(Self::Dimensions),
            32 => Some(Self::SanitizerCounts),
            40 => Some(Self::LogStrings),
            41 => Some(Self::Logs),
            42 => Some(Self::LogAttrs),
            43 => Some(Self::LogChunkMeta),
            50 => Some(Self::SpanStrings),
            51 => Some(Self::Spans),
            52 => Some(Self::SpanAttrs),
            53 => Some(Self::SpanEvents),
            54 => Some(Self::SpanLinks),
            55 => Some(Self::SpanChunkMeta),
            60 => Some(Self::MetricStrings),
            61 => Some(Self::MetricSeries),
            62 => Some(Self::MetricPoints),
            63 => Some(Self::MetricHistograms),
            64 => Some(Self::MetricChunkMeta),
            91 => Some(Self::WalBatch),
            _ => None,
        }
    }

    #[must_use]
    pub const fn signal(self) -> Option<Signal> {
        match self as u16 {
            1..=32 => Some(Signal::Profile),
            40..=43 => Some(Signal::Logs),
            50..=55 => Some(Signal::Traces),
            60..=64 => Some(Signal::Metrics),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_chunk_table(self) -> bool {
        (self as u16) <= 32
    }

    #[must_use]
    pub const fn needed_for_flame(self) -> bool {
        matches!(
            self,
            Self::Strings
                | Self::Settings
                | Self::Modules
                | Self::Processes
                | Self::Threads
                | Self::Frames
                | Self::Stacks
                | Self::Samples
                | Self::SampleRanges
                | Self::FrameSymbols
                | Self::Lines
                | Self::Functions
                | Self::Chunk
                | Self::Dimensions
        )
    }
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct ObjectHeader {
    pub magic: [u8; 8],
    pub version: U32,
    pub kind: u8,
    pub level: u8,
    pub flags: U16,
    pub created_at: I64,
    pub writer: U64,
    pub key_seed: U64,
    pub reserved: U64,
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct PartListHeader {
    pub magic: [u8; 8],
    pub parts: U32,
    pub sections: U32,
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct PartEntry {
    pub org_id: U64,
    pub project_id: U64,
    pub starts_at: I64,
    pub ends_at: I64,
    pub byte_start: U64,
    pub byte_len: U64,
    pub first_section: U32,
    pub section_count: U32,
    pub signal: u8,
    pub part: u8,
    pub reserved: [u8; 6],
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct SectionEntry {
    pub offset: U64,
    pub stored_len: U32,
    pub rows: U32,
    pub key: U64,
    pub checksum: U64,
    pub kind: U16,
    pub reserved: [u8; 6],
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct ObjectTrailer {
    pub list_off: U64,
    pub list_len: U64,
    pub list_uncompressed_len: U64,
    pub list_checksum: U64,
    pub magic: [u8; 8],
}

const _: () = assert!(size_of::<ObjectHeader>() == OBJECT_HEADER_LEN);
const _: () = assert!(size_of::<PartListHeader>() == PART_LIST_HEADER_LEN);
const _: () = assert!(size_of::<PartEntry>() == PART_ENTRY_LEN);
const _: () = assert!(size_of::<SectionEntry>() == SECTION_ENTRY_LEN);
const _: () = assert!(size_of::<ObjectTrailer>() == TRAILER_LEN);

#[must_use]
pub fn derive_key_seed(kind: ObjectKind, level: ObjectLevel, created_at: i64, writer: u64) -> u64 {
    let mut buf = [0_u8; 26];
    buf[0..8].copy_from_slice(&OBJECT_MAGIC);
    buf[8] = kind as u8;
    buf[9] = level as u8;
    buf[10..18].copy_from_slice(&created_at.to_le_bytes());
    buf[18..26].copy_from_slice(&writer.to_le_bytes());
    XxHash3_64::oneshot(&buf)
}

/// Computes a domain-separated `xxHash3` checksum over `section_body`.
///
/// Binds the hash to tenant IDs, `part_index`, `kind`, and `section_key` so
/// sections cannot be spliced across parts, tenants, or objects.
#[must_use]
pub fn section_checksum(
    key_seed: u64,
    org_id: u64,
    project_id: u64,
    part_index: u32,
    kind: u16,
    section_key: u64,
    section_body: &[u8],
) -> u64 {
    let mut ctx = [0_u8; 38];
    ctx[0..8].copy_from_slice(&key_seed.to_le_bytes());
    ctx[8..16].copy_from_slice(&org_id.to_le_bytes());
    ctx[16..24].copy_from_slice(&project_id.to_le_bytes());
    ctx[24..28].copy_from_slice(&part_index.to_le_bytes());
    ctx[28..30].copy_from_slice(&kind.to_le_bytes());
    ctx[30..38].copy_from_slice(&section_key.to_le_bytes());
    let derived_seed = XxHash3_64::oneshot(&ctx);
    XxHash3_64::oneshot_with_seed(derived_seed, section_body)
}

#[must_use]
pub fn part_list_checksum(header: &ObjectHeader, stored_list: &[u8]) -> u64 {
    let header_hash = XxHash3_64::oneshot(header.as_bytes());
    XxHash3_64::oneshot_with_seed(header_hash ^ 0x504c_5f43_484b_0002, stored_list)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedSection {
    pub kind: SectionKind,
    pub rows: u32,
    pub key: u64,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionMeta {
    pub kind: u16,
    pub key: u64,
    pub offset: u64,
    pub stored_len: u32,
    pub rows: u32,
    pub checksum: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartMeta {
    pub part_index: u32,
    pub org_id: u64,
    pub project_id: u64,
    pub starts_at: i64,
    pub ends_at: i64,
    pub byte_start: u64,
    pub byte_len: u64,
    pub signal: Signal,
    pub part: PartKind,
    pub sections: Vec<SectionMeta>,
}

#[derive(Debug, Clone, Copy)]
pub struct RawSection<'a> {
    pub kind: SectionKind,
    pub key: u64,
    pub rows: u32,
    pub checksum: u64,
    pub bytes: &'a [u8],
}

#[derive(Debug, Clone)]
pub struct PartSpec {
    pub org_id: u64,
    pub project_id: u64,
    pub starts_at: i64,
    pub ends_at: i64,
    pub signal: Signal,
    pub part: PartKind,
    pub sections: Vec<EncodedSection>,
}

#[derive(Debug, Clone, Copy)]
pub struct PartSpecRef<'a> {
    pub org_id: u64,
    pub project_id: u64,
    pub starts_at: i64,
    pub ends_at: i64,
    pub signal: Signal,
    pub part: PartKind,
    pub sections: &'a [EncodedSection],
}

#[must_use]
pub fn encode_section_index(part_index: u32, sections: &[SectionMeta]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + sections.len() * 24);
    out.push(1_u8);
    codec::write_varint(u64::from(part_index), &mut out);
    codec::write_varint(sections.len() as u64, &mut out);
    let mut prev_offset = 0_u64;
    for sec in sections {
        out.extend_from_slice(&sec.kind.to_le_bytes());
        codec::write_varint(sec.key, &mut out);
        let delta = sec.offset.wrapping_sub(prev_offset);
        codec::write_varint(codec::zigzag_encode(delta.cast_signed()), &mut out);
        prev_offset = sec.offset;
        codec::write_varint(u64::from(sec.stored_len), &mut out);
        codec::write_varint(u64::from(sec.rows), &mut out);
        out.extend_from_slice(&sec.checksum.to_le_bytes());
    }
    out
}

pub fn decode_section_index(bytes: &[u8]) -> Result<(u32, Vec<SectionMeta>), ObjectError> {
    let mut at = 0_usize;
    let version = *bytes.get(at).ok_or(ObjectError::Truncated)?;
    at += 1;
    if version != 1 {
        return Err(ObjectError::UnknownValue {
            what: "section_index version",
            value: u64::from(version),
        });
    }
    let part_index = u32::try_from(codec::read_varint(bytes, &mut at)?)
        .map_err(|_| ObjectError::Limit("part_index exceeds u32"))?;
    let count = usize::try_from(codec::read_varint(bytes, &mut at)?)
        .map_err(|_| ObjectError::Limit("section_index count overflow"))?;
    if count > MAX_SECTIONS {
        return Err(ObjectError::Limit("too many sections in section_index"));
    }

    let remaining = bytes.len().saturating_sub(at);
    let mut sections = Vec::with_capacity(count.min(remaining / 14));
    let mut prev_offset = 0_u64;
    for _ in 0..count {
        let kind_bytes: [u8; 2] = bytes
            .get(at..at + 2)
            .and_then(|s| s.try_into().ok())
            .ok_or(ObjectError::Truncated)?;
        at += 2;
        let kind = u16::from_le_bytes(kind_bytes);
        let key = codec::read_varint(bytes, &mut at)?;
        let delta_raw = codec::read_varint(bytes, &mut at)?;
        let offset = prev_offset.wrapping_add(codec::zigzag_decode(delta_raw).cast_unsigned());
        prev_offset = offset;
        let stored_len = u32::try_from(codec::read_varint(bytes, &mut at)?)
            .map_err(|_| ObjectError::Limit("stored_len exceeds u32"))?;
        let rows = u32::try_from(codec::read_varint(bytes, &mut at)?)
            .map_err(|_| ObjectError::Limit("rows exceeds u32"))?;
        let chk_bytes: [u8; 8] = bytes
            .get(at..at + 8)
            .and_then(|s| s.try_into().ok())
            .ok_or(ObjectError::Truncated)?;
        at += 8;
        let checksum = u64::from_le_bytes(chk_bytes);
        sections.push(SectionMeta {
            kind,
            key,
            offset,
            stored_len,
            rows,
            checksum,
        });
    }

    if at != bytes.len() {
        return Err(ObjectError::Layout(
            "trailing bytes in section_index".into(),
        ));
    }

    Ok((part_index, sections))
}

mod reader;
mod writer;

pub use reader::{
    ObjectFooterMeta, ObjectReader, parse_object_header, parse_stored_part_list, parse_trailer,
    verify_section_slice,
};
pub use writer::ObjectWriter;
