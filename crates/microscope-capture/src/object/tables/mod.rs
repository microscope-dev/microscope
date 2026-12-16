//! Columnar table codecs bridging `SoA` `Capture`/`ChunkData` and `SectionWriter`/
//! `SectionReader`, plus chunk merging, time rounding, and decode-budget checks.

mod decode;
mod decode_syscalls;
mod encode_core;
mod encode_syscalls;

pub use decode::{
    CheckedSymbols, FlameBundle, SharedSymbols, decode_event_bundle, decode_event_bundle_budgeted,
    decode_event_bundle_lent, decode_event_bundle_lent_with_str_map, decode_flame_bundle,
    decode_flame_tables, decode_flame_tables_budgeted, decode_tables, decode_tables_budgeted,
};
pub use encode_core::{
    SharedStringIndex, encode_event_bundle, encode_event_bundle_with_index, encode_tables,
};

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use foldhash::HashMap;

use crate::capture::records::{
    AccountingTable, FramesTable, FunctionsTable, GapsTable, LinesTable, MappingsTable,
    MarkersTable, ModulesTable, NONE, OffCpuTable, PlotsTable, ProcessesTable, RangesTable,
    SamplesTable, SettingsTable, SitesTable, StacksTable, SyscallErrnosTable, SyscallNotesTable,
    SyscallStatsTable, SyscallsTable, TaskWaitsTable, TasksTable, ThreadRangesTable, ThreadsTable,
    UNSEEN, ZoneRangesTable, ZonesTable,
};
use crate::capture::{Capture, CaptureBuilder};
use crate::syscalls::specs;
use crate::syscalls::{Abi, SyscallId};

use super::codec::{
    Coding, NO_KEY_COLUMN, PageReader, SectionWriter, WHOLE_SECTION_GROUP, delta_encode_i64,
    encode_dict_u64, encode_varints, relative_encode_i64, relative_encode_u64, zigzag_encode,
};
use super::{EncodedSection, MAX_TOTAL_ROWS, ObjectError, SectionKind, TimeUnit};

pub const TABLE_VERSION: u8 = 2;
const NOTE_BLOBS_ARGUMENT: u8 = u8::MAX;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkRow {
    pub agent: u64,
    pub number: u64,
    pub start: i64,
    pub end: i64,
    pub sampled_ns: u64,
    pub preset: u8,
    pub time_unit: TimeUnit,
    pub policy: u64,
    pub rules: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DimensionRow {
    pub process: u32,
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SanitizerCountRow {
    pub rule: String,
    pub field: u16,
    pub fired: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChunkData {
    pub capture: Capture,
    pub chunks: Vec<ChunkRow>,
    pub dimensions: Vec<DimensionRow>,
    pub sanitizer_counts: Vec<SanitizerCountRow>,
}

impl ChunkData {
    #[must_use]
    pub fn time_bounds(&self) -> (i64, i64) {
        let mut start = i64::MAX;
        let mut end = i64::MIN;
        for chunk in &self.chunks {
            start = start.min(chunk.start);
            end = end.max(chunk.end);
        }

        if start <= end {
            return (start, end);
        }

        let (cap_start, cap_end) = self.capture.span();
        (cap_start, cap_end.max(cap_start))
    }
}

/// Fast conservative upper-bound check that `sections` will decode within
/// `budget_limit`, falling back to an actual budgeted decode only when the
/// estimate exceeds the limit.
pub fn verify_chunk_decode_budget(
    data: &ChunkData,
    sections: &[super::EncodedSection],
    budget_limit: usize,
) -> Result<(), ObjectError> {
    let capture = &data.capture;
    let mut upper = 0_usize;
    for sec in sections {
        let reader = super::SectionReader::open(&sec.bytes, sec.kind)?;
        for page in reader.pages() {
            upper = upper.saturating_add(page.uncompressed_len.get() as usize);
        }
    }

    let add_table = |acc: usize, rows: usize, row_size: usize, u64_cols: usize| -> usize {
        acc.saturating_add(rows.saturating_mul(row_size.saturating_add(u64_cols * 8)))
    };

    upper = upper
        .saturating_add(capture.strings.len().saturating_mul(3))
        .saturating_add(capture.syscall_blobs.len().saturating_mul(3));
    for (rows, row_bytes, extra_cols) in [
        (capture.settings.len(), SettingsTable::ROW_BYTES, 10),
        (capture.modules.len(), ModulesTable::ROW_BYTES, 10),
        (capture.processes.len(), ProcessesTable::ROW_BYTES, 10),
        (capture.threads.len(), ThreadsTable::ROW_BYTES, 10),
        (capture.mappings.len(), MappingsTable::ROW_BYTES, 12),
        (capture.frames.len(), FramesTable::ROW_BYTES, 10),
        (capture.stacks.len(), StacksTable::ROW_BYTES, 10),
        (
            capture.sample_ranges.len(),
            ThreadRangesTable::ROW_BYTES,
            10,
        ),
        (capture.samples.len(), SamplesTable::ROW_BYTES, 10),
        (capture.frame_symbols.len(), RangesTable::ROW_BYTES, 10),
        (capture.lines.len(), LinesTable::ROW_BYTES, 10),
        (capture.functions.len(), FunctionsTable::ROW_BYTES, 10),
        (capture.accounting.len(), AccountingTable::ROW_BYTES, 10),
        (
            capture.off_cpu_ranges.len(),
            ThreadRangesTable::ROW_BYTES,
            10,
        ),
        (capture.off_cpu.len(), OffCpuTable::ROW_BYTES, 10),
        (capture.sites.len(), SitesTable::ROW_BYTES, 10),
        (capture.zones.len(), ZonesTable::ROW_BYTES, 10),
        (capture.zone_ranges.len(), ZoneRangesTable::ROW_BYTES, 10),
        (capture.plots.len(), PlotsTable::ROW_BYTES, 10),
        (capture.markers.len(), MarkersTable::ROW_BYTES, 10),
        (capture.tasks.len(), TasksTable::ROW_BYTES, 12),
        (capture.task_waits.len(), TaskWaitsTable::ROW_BYTES, 10),
        (capture.gaps.len(), GapsTable::ROW_BYTES, 10),
        (capture.syscalls.len(), SyscallsTable::ROW_BYTES, 28),
        (
            capture.syscall_notes.len(),
            SyscallNotesTable::ROW_BYTES,
            16,
        ),
        (
            capture.syscall_stats.len(),
            SyscallStatsTable::ROW_BYTES,
            16,
        ),
        (
            capture.syscall_errnos.len(),
            SyscallErrnosTable::ROW_BYTES,
            10,
        ),
        (data.chunks.len(), size_of::<ChunkRow>(), 10),
        (data.dimensions.len(), size_of::<DimensionRow>(), 6),
        (
            data.sanitizer_counts.len(),
            size_of::<SanitizerCountRow>(),
            6,
        ),
    ] {
        upper = add_table(upper, rows, row_bytes, extra_cols);
    }
    for row in &data.chunks {
        upper = upper.saturating_add(row.rules.len());
    }
    for row in &data.dimensions {
        upper = upper
            .saturating_add(row.name.len())
            .saturating_add(row.value.len());
    }
    for row in &data.sanitizer_counts {
        upper = upper.saturating_add(row.rule.len());
    }

    if upper > budget_limit {
        let raw: Vec<super::RawSection<'_>> = sections
            .iter()
            .map(|s| super::RawSection {
                kind: s.kind,
                rows: s.rows,
                key: s.key,
                checksum: 0,
                bytes: &s.bytes,
            })
            .collect();
        let _ = decode_tables_budgeted(&raw, budget_limit)?;
    }
    Ok(())
}

/// Maps `Capture` byte-offset string IDs to dense 1-based indices (`0` = `NONE`)
/// for compact delta/varint column encoding.
pub struct StringEncodeMap {
    offset_to_id: HashMap<u32, u32>,
    count: u32,
}

impl StringEncodeMap {
    pub fn from_pool(pool: &[u8]) -> Result<Self, ObjectError> {
        let mut offset_to_id = HashMap::default();
        let mut count = 0_u32;
        let mut at = 0_usize;
        while at < pool.len() {
            let off = u32::try_from(at)
                .map_err(|_| ObjectError::Limit("string pool offset exceeds u32"))?;
            offset_to_id.insert(off, count);
            count = count
                .checked_add(1)
                .ok_or(ObjectError::Limit("string count exceeds u32"))?;
            let rel = memchr::memchr(0, &pool[at..])
                .ok_or_else(|| ObjectError::Capture("string pool is not NUL-terminated".into()))?;
            at += rel + 1;
        }
        Ok(Self {
            offset_to_id,
            count,
        })
    }

    pub(super) const fn from_raw_map(offset_to_id: HashMap<u32, u32>, count: u32) -> Self {
        Self {
            offset_to_id,
            count,
        }
    }

    #[must_use]
    pub const fn count(&self) -> u32 {
        self.count
    }

    pub fn encode_ref(&self, offset: u32) -> Result<u64, ObjectError> {
        if offset == NONE {
            return Ok(0);
        }
        let &id = self.offset_to_id.get(&offset).ok_or_else(|| {
            ObjectError::Capture(format!("string offset {offset} not found in pool"))
        })?;
        Ok(u64::from(id) + 1)
    }

    pub fn encode_refs<I>(&self, offsets: I) -> Result<Vec<u64>, ObjectError>
    where
        I: IntoIterator<Item = u32>,
    {
        offsets
            .into_iter()
            .map(|off| self.encode_ref(off))
            .collect()
    }
}

#[derive(Debug)]
pub struct StringDecodeMap {
    offsets: Vec<u32>,
}

impl StringDecodeMap {
    pub fn from_pool(pool: &[u8]) -> Result<Self, ObjectError> {
        let mut offsets = Vec::new();
        let mut at = 0_usize;
        while at < pool.len() {
            let off = u32::try_from(at)
                .map_err(|_| ObjectError::Limit("string pool offset exceeds u32"))?;
            offsets.push(off);
            let rel = memchr::memchr(0, &pool[at..])
                .ok_or_else(|| ObjectError::Capture("string pool is not NUL-terminated".into()))?;
            at += rel + 1;
        }
        Ok(Self { offsets })
    }

    pub fn decode_ref(&self, code: u64) -> Result<u32, ObjectError> {
        if code == 0 {
            return Ok(NONE);
        }
        let idx = usize::try_from(code - 1)
            .map_err(|_| ObjectError::Capture("dense string id overflow".into()))?;
        self.offsets
            .get(idx)
            .copied()
            .ok_or_else(|| ObjectError::Capture("dense string id out of bounds".into()))
    }

    pub fn decode_refs(&self, codes: &[u64]) -> Result<Vec<u32>, ObjectError> {
        codes.iter().map(|&c| self.decode_ref(c)).collect()
    }

    pub fn decode_refs_u32(&self, codes: &[u32]) -> Result<Vec<u32>, ObjectError> {
        codes
            .iter()
            .map(|&c| self.decode_ref(u64::from(c)))
            .collect()
    }
}

fn transform_times(times: &mut [i64], f: impl Fn(i64) -> i64) {
    for t in times {
        if *t != UNSEEN {
            *t = f(*t);
        }
    }
}

fn transform_intervals(starts: &mut [i64], ends: &mut [i64], f: impl Fn(i64) -> i64) {
    for (s, e) in starts.iter_mut().zip(ends.iter_mut()) {
        let new_s = if *s == UNSEEN { UNSEEN } else { f(*s) };
        let new_e = if *e == UNSEEN { UNSEEN } else { f(*e) };
        *s = new_s;
        *e = new_e.max(new_s);
    }
}

pub fn shift_capture_times(capture: &mut Capture, delta_ns: i64) {
    if delta_ns == 0 {
        return;
    }
    let shift = |t: i64| t.saturating_add(delta_ns);

    transform_intervals(
        &mut capture.processes.start,
        &mut capture.processes.end,
        shift,
    );
    transform_intervals(&mut capture.threads.start, &mut capture.threads.end, shift);
    transform_intervals(&mut capture.zones.start, &mut capture.zones.end, shift);
    transform_intervals(
        &mut capture.tasks.first_seen,
        &mut capture.tasks.last_seen,
        shift,
    );
    transform_intervals(&mut capture.gaps.start, &mut capture.gaps.end, shift);
    for col in [
        &mut capture.mappings.time,
        &mut capture.samples.time,
        &mut capture.off_cpu.time,
        &mut capture.plots.time,
        &mut capture.markers.time,
        &mut capture.task_waits.time,
        &mut capture.syscalls.entered,
        &mut capture.syscalls.exited,
        &mut capture.syscall_notes.time,
    ] {
        transform_times(col, shift);
    }

    let mut updated_settings = Vec::new();
    for (idx, setting) in capture.settings.iter().enumerate() {
        let key = capture.string(setting.key);
        if matches!(key, "start" | "end")
            && let Ok(val) = capture.string(setting.value).parse::<i64>()
        {
            let shifted = if val == UNSEEN { UNSEEN } else { shift(val) };
            updated_settings.push((idx, shifted.to_string()));
        }
    }
    for (idx, text) in updated_settings {
        if let Ok(offset) = u32::try_from(capture.strings.len()) {
            capture.strings.extend_from_slice(text.as_bytes());
            capture.strings.push(0);
            if let Some(slot) = capture.settings.value.get_mut(idx) {
                *slot = offset;
            }
        }
    }
}

pub fn round_capture_times(capture: &mut Capture, unit: TimeUnit) {
    if unit == TimeUnit::Ns {
        return;
    }
    let round = |t: i64| unit.round_down(t);

    transform_intervals(
        &mut capture.processes.start,
        &mut capture.processes.end,
        round,
    );
    transform_intervals(&mut capture.threads.start, &mut capture.threads.end, round);
    transform_intervals(&mut capture.zones.start, &mut capture.zones.end, round);
    transform_intervals(
        &mut capture.tasks.first_seen,
        &mut capture.tasks.last_seen,
        round,
    );
    transform_intervals(&mut capture.gaps.start, &mut capture.gaps.end, round);
    for (time, duration) in capture
        .off_cpu
        .time
        .iter_mut()
        .zip(capture.off_cpu.duration.iter_mut())
    {
        let raw_t = *time;
        let s = if raw_t == UNSEEN {
            UNSEEN
        } else {
            round(raw_t)
        };
        let end_raw = raw_t.saturating_add_unsigned(*duration);
        let e = (if end_raw == UNSEEN {
            UNSEEN
        } else {
            round(end_raw)
        })
        .max(s);
        *time = s;
        *duration = e.abs_diff(s);
    }
    for col in [
        &mut capture.mappings.time,
        &mut capture.samples.time,
        &mut capture.plots.time,
        &mut capture.markers.time,
        &mut capture.task_waits.time,
        &mut capture.syscalls.entered,
        &mut capture.syscalls.exited,
        &mut capture.syscall_notes.time,
    ] {
        transform_times(col, round);
    }
}

pub fn merge_chunks(chunks: &[ChunkData]) -> Result<ChunkData, ObjectError> {
    let mut merger = ChunkMerger::default();
    for chunk in chunks {
        merger.push(chunk);
    }
    merger.finish()
}

/// Merges chunks one at a time, so a caller can hand each one over and drop it, or lend it
/// tables it gives back, before the next. [`merge_chunks`] over the same chunks gives the same
/// result.
#[derive(Debug, Default)]
pub struct ChunkMerger {
    builder: CaptureBuilder,
    chunks: Vec<ChunkRow>,
    dimensions: Vec<DimensionRow>,
    seen_dims: BTreeSet<(u32, String, String)>,
    counts: BTreeMap<(String, u16), u64>,
}

impl ChunkMerger {
    pub fn push(&mut self, chunk: &ChunkData) {
        let remap = self.builder.absorb(&chunk.capture);
        self.chunks.extend(chunk.chunks.iter().cloned());
        for dim in &chunk.dimensions {
            let process = if dim.process == NONE {
                NONE
            } else {
                remap.process(dim.process)
            };
            if self
                .seen_dims
                .insert((process, dim.name.clone(), dim.value.clone()))
            {
                self.dimensions.push(DimensionRow {
                    process,
                    name: dim.name.clone(),
                    value: dim.value.clone(),
                });
            }
        }
        for row in &chunk.sanitizer_counts {
            let entry = self
                .counts
                .entry((row.rule.clone(), row.field))
                .or_default();
            *entry = entry.saturating_add(row.fired);
        }
    }

    pub fn finish(self) -> Result<ChunkData, ObjectError> {
        let capture = self.builder.finish_read().map_err(ObjectError::Capture)?;
        let sanitizer_counts = self
            .counts
            .into_iter()
            .map(|((rule, field), fired)| SanitizerCountRow { rule, field, fired })
            .collect();

        Ok(ChunkData {
            capture,
            chunks: self.chunks,
            dimensions: self.dimensions,
            sanitizer_counts,
        })
    }
}

const fn abi_of(code: u8) -> Option<Abi> {
    match code {
        0 => Some(Abi::X86_64),
        1 => Some(Abi::X86_32),
        2 => Some(Abi::X32),
        _ => None,
    }
}

#[must_use]
pub fn syscall_arg_count(abi: u8, number: u32) -> usize {
    abi_of(abi)
        .and_then(|abi| specs::spec(SyscallId::new(abi, number)))
        .map_or(6, |spec| spec.args.len().min(6))
}

fn count_u32(len: usize) -> Result<u32, ObjectError> {
    if len > MAX_TOTAL_ROWS {
        return Err(ObjectError::Limit("table row count exceeds limit"));
    }

    u32::try_from(len).map_err(|_| ObjectError::Limit("table row count exceeds u32"))
}

fn u32_from_u64(value: u64, what: &str) -> Result<u32, ObjectError> {
    u32::try_from(value).map_err(|_| ObjectError::Layout(format!("{what} exceeds u32")))
}

/// Fluent columnar writer for whole-section capture tables operating directly on
/// native `SoA` column slices.
pub(super) struct TableWriter {
    writer: SectionWriter,
    time_unit: TimeUnit,
    base: i64,
}

impl TableWriter {
    pub(super) fn new(
        kind: SectionKind,
        rows: usize,
        time_unit: TimeUnit,
        base: i64,
        zstd_level: i32,
    ) -> Result<Self, ObjectError> {
        Ok(Self {
            writer: SectionWriter::new(
                kind,
                TABLE_VERSION,
                time_unit,
                count_u32(rows)?,
                base,
                zstd_level,
            ),
            time_unit,
            base,
        })
    }

    pub(super) fn str_delta(
        &mut self,
        col: u8,
        refs: &[u32],
        str_map: &StringEncodeMap,
    ) -> Result<(), ObjectError> {
        let encoded = str_map.encode_refs(refs.iter().copied())?;
        add_delta_u64_col(&mut self.writer, WHOLE_SECTION_GROUP, col, &encoded)
    }

    pub(super) fn u32_delta(&mut self, col: u8, vals: &[u32]) -> Result<(), ObjectError> {
        let widened: Vec<u64> = vals.iter().map(|&v| u64::from(v)).collect();
        add_delta_u64_col(&mut self.writer, WHOLE_SECTION_GROUP, col, &widened)
    }

    pub(super) fn u32_plain(&mut self, col: u8, vals: &[u32]) -> Result<(), ObjectError> {
        let widened: Vec<u64> = vals.iter().map(|&v| u64::from(v)).collect();
        add_plain_u64_col(&mut self.writer, WHOLE_SECTION_GROUP, col, &widened)
    }

    pub(super) fn u32_dict(&mut self, col: u8, vals: &[u32]) -> Result<(), ObjectError> {
        let widened: Vec<u64> = vals.iter().map(|&v| u64::from(v)).collect();
        self.writer.add_column_owned(
            WHOLE_SECTION_GROUP,
            col,
            Coding::DictVarint,
            NO_KEY_COLUMN,
            encode_dict_u64(&widened),
        )
    }

    pub(super) fn u8_plain(&mut self, col: u8, vals: &[u8]) -> Result<(), ObjectError> {
        let widened: Vec<u64> = vals.iter().map(|&v| u64::from(v)).collect();
        add_plain_u64_col(&mut self.writer, WHOLE_SECTION_GROUP, col, &widened)
    }

    pub(super) fn u64_delta(&mut self, col: u8, vals: &[u64]) -> Result<(), ObjectError> {
        add_delta_u64_col(&mut self.writer, WHOLE_SECTION_GROUP, col, vals)
    }

    pub(super) fn u64_plain(&mut self, col: u8, vals: &[u64]) -> Result<(), ObjectError> {
        add_plain_u64_col(&mut self.writer, WHOLE_SECTION_GROUP, col, vals)
    }

    pub(super) fn u64_rel(
        &mut self,
        col: u8,
        key_col: u8,
        vals: &[u64],
        anchors: &[u64],
    ) -> Result<(), ObjectError> {
        add_u64_col(
            &mut self.writer,
            WHOLE_SECTION_GROUP,
            col,
            Coding::VarintRelative,
            key_col,
            &relative_encode_u64(vals, anchors),
        )
    }

    pub(super) fn i64_zigzag_plain(&mut self, col: u8, vals: &[i64]) -> Result<(), ObjectError> {
        let encoded: Vec<u64> = vals.iter().map(|&v| zigzag_encode(v)).collect();
        add_plain_u64_col(&mut self.writer, WHOLE_SECTION_GROUP, col, &encoded)
    }

    pub(super) fn stack_delta(
        &mut self,
        col: u8,
        stacks: &[u32],
        old_to_dfs: Option<&[u32]>,
    ) -> Result<(), ObjectError> {
        let remapped: Vec<u64> = stacks
            .iter()
            .map(|&s| u64::from(remap_stack(s, old_to_dfs)))
            .collect();
        add_delta_u64_col(&mut self.writer, WHOLE_SECTION_GROUP, col, &remapped)
    }

    pub(super) fn time_delta<'a>(
        &mut self,
        col: u8,
        times: &'a [i64],
    ) -> Result<Cow<'a, [i64]>, ObjectError> {
        let units: Cow<'a, [i64]> = if self.time_unit == TimeUnit::Ns {
            Cow::Borrowed(times)
        } else {
            Cow::Owned(times.iter().map(|&t| self.time_unit.to_units(t)).collect())
        };
        add_u64_col(
            &mut self.writer,
            WHOLE_SECTION_GROUP,
            col,
            Coding::VarintDelta,
            NO_KEY_COLUMN,
            &delta_encode_i64(&units, self.base),
        )?;
        Ok(units)
    }

    pub(super) fn time_rel(
        &mut self,
        col: u8,
        key_col: u8,
        ends: &[i64],
        anchor_units: &[i64],
    ) -> Result<(), ObjectError> {
        let end_units: Cow<'_, [i64]> = if self.time_unit == TimeUnit::Ns {
            Cow::Borrowed(ends)
        } else {
            Cow::Owned(ends.iter().map(|&t| self.time_unit.to_units(t)).collect())
        };
        add_u64_col(
            &mut self.writer,
            WHOLE_SECTION_GROUP,
            col,
            Coding::VarintRelative,
            key_col,
            &relative_encode_i64(&end_units, anchor_units),
        )
    }

    pub(super) fn bytes_col(&mut self, col: u8, bytes: &[u8]) -> Result<(), ObjectError> {
        self.writer.add_column(
            WHOLE_SECTION_GROUP,
            col,
            Coding::Bytes,
            NO_KEY_COLUMN,
            bytes,
        )
    }

    pub(super) fn finish(self, key: u64) -> Result<EncodedSection, ObjectError> {
        self.writer.finish(key)
    }
}

fn add_u64_col(
    writer: &mut SectionWriter,
    group: u16,
    col: u8,
    coding: Coding,
    key: u8,
    values: &[u64],
) -> Result<(), ObjectError> {
    if coding == Coding::VarintPlain
        && let Some(&first) = values.first()
        && values.iter().all(|&v| v == first)
    {
        return writer.add_constant(group, col, first);
    }
    let encoded = encode_varints(values);
    writer.add_column_owned(group, col, coding, key, encoded)
}

fn add_delta_u64_col(
    writer: &mut SectionWriter,
    group: u16,
    col: u8,
    values: &[u64],
) -> Result<(), ObjectError> {
    writer.add_u64_smart(group, col, values, true)
}

fn add_plain_u64_col(
    writer: &mut SectionWriter,
    group: u16,
    col: u8,
    values: &[u64],
) -> Result<(), ObjectError> {
    writer.add_u64_smart(group, col, values, false)
}

fn read_u64_col(
    page: &PageReader<'_>,
    group: u16,
    col: u8,
    count: usize,
) -> Result<Vec<u64>, ObjectError> {
    page.column(group, col)?
        .decode_raw_u64(count, page.budget())
}

fn read_delta_u64_col(
    page: &PageReader<'_>,
    group: u16,
    col: u8,
    count: usize,
) -> Result<Vec<u64>, ObjectError> {
    page.column(group, col)?.decode_u64(count, page.budget())
}

fn read_u32_col(
    page: &PageReader<'_>,
    group: u16,
    col: u8,
    count: usize,
) -> Result<Vec<u32>, ObjectError> {
    page.column(group, col)?.decode_u32(count, page.budget())
}

fn read_u8_col(
    page: &PageReader<'_>,
    group: u16,
    col: u8,
    count: usize,
) -> Result<Vec<u8>, ObjectError> {
    page.column(group, col)?.decode_u8(count, page.budget())
}

fn read_string_col(
    page: &PageReader<'_>,
    group: u16,
    col: u8,
    count: usize,
    strings: &StringDecodeMap,
) -> Result<Vec<u32>, ObjectError> {
    let mut codes = page.column(group, col)?.decode_u32(count, page.budget())?;
    for slot in &mut codes {
        *slot = strings.decode_ref(u64::from(*slot))?;
    }
    Ok(codes)
}

fn read_time_col(
    page: &PageReader<'_>,
    time_unit: TimeUnit,
    base_time: i64,
    group: u16,
    col: u8,
    count: usize,
) -> Result<Vec<i64>, ObjectError> {
    if let Some(budget) = page.budget() {
        budget.take(count.saturating_mul(size_of::<i64>()))?;
    }
    let mut cursor = page.column(group, col)?.cursor(count, false)?;
    let mut out = Vec::with_capacity(count);
    let mut prev = base_time;
    match time_unit {
        TimeUnit::Ns => {
            for _ in 0..count {
                let raw = cursor.next_u64()?;
                let value = prev.wrapping_add(super::codec::zigzag_decode(raw));
                out.push(value);
                prev = value;
            }
        }
        TimeUnit::Us => {
            for _ in 0..count {
                let raw = cursor.next_u64()?;
                let value = prev.wrapping_add(super::codec::zigzag_decode(raw));
                out.push(value.saturating_mul(1_000));
                prev = value;
            }
        }
        TimeUnit::Ms => {
            for _ in 0..count {
                let raw = cursor.next_u64()?;
                let value = prev.wrapping_add(super::codec::zigzag_decode(raw));
                out.push(value.saturating_mul(1_000_000));
                prev = value;
            }
        }
    }
    cursor.finish()?;
    Ok(out)
}

fn read_time_units_col(
    page: &PageReader<'_>,
    base_time: i64,
    group: u16,
    col: u8,
    count: usize,
) -> Result<Vec<i64>, ObjectError> {
    if let Some(budget) = page.budget() {
        budget.take(count.saturating_mul(size_of::<i64>()))?;
    }
    let mut cursor = page.column(group, col)?.cursor(count, false)?;
    let mut out = Vec::with_capacity(count);
    let mut prev = base_time;
    for _ in 0..count {
        let raw = cursor.next_u64()?;
        let value = prev.wrapping_add(super::codec::zigzag_decode(raw));
        out.push(value);
        prev = value;
    }
    cursor.finish()?;
    Ok(out)
}

fn read_relative_time_col(
    page: &PageReader<'_>,
    time_unit: TimeUnit,
    group: u16,
    col: u8,
    anchors_units: &[i64],
) -> Result<Vec<i64>, ObjectError> {
    let count = anchors_units.len();
    if let Some(budget) = page.budget() {
        budget.take(count.saturating_mul(size_of::<i64>()))?;
    }
    let mut cursor = page.column(group, col)?.cursor(count, false)?;
    let mut out = Vec::with_capacity(count);
    match time_unit {
        TimeUnit::Ns => {
            for &anchor in anchors_units {
                let raw = cursor.next_u64()?;
                out.push(anchor.wrapping_add(super::codec::zigzag_decode(raw)));
            }
        }
        TimeUnit::Us => {
            for &anchor in anchors_units {
                let raw = cursor.next_u64()?;
                out.push(
                    anchor
                        .wrapping_add(super::codec::zigzag_decode(raw))
                        .saturating_mul(1_000),
                );
            }
        }
        TimeUnit::Ms => {
            for &anchor in anchors_units {
                let raw = cursor.next_u64()?;
                out.push(
                    anchor
                        .wrapping_add(super::codec::zigzag_decode(raw))
                        .saturating_mul(1_000_000),
                );
            }
        }
    }
    cursor.finish()?;
    Ok(out)
}

fn units_to_nanos_in_place(units: &mut [i64], time_unit: TimeUnit) {
    if time_unit != TimeUnit::Ns {
        for v in units {
            *v = time_unit.to_nanos(*v);
        }
    }
}

fn prefix_sum_u32(counts: &[u32]) -> Vec<u32> {
    let mut starts = Vec::with_capacity(counts.len());
    let mut next = 0_u32;
    for &count in counts {
        starts.push(next);
        next = next.saturating_add(count);
    }
    starts
}

type InternedStrings<'a> = (Cow<'a, [u8]>, Vec<u32>, Vec<(u32, u32)>, Vec<u32>);

fn intern_extra_strings(data: &ChunkData) -> InternedStrings<'_> {
    let base_pool = &data.capture.strings;
    if data.chunks.is_empty() && data.dimensions.is_empty() && data.sanitizer_counts.is_empty() {
        return (Cow::Borrowed(base_pool), Vec::new(), Vec::new(), Vec::new());
    }

    let mut existing_index: HashMap<&str, u32> = HashMap::default();
    let mut at = 0_usize;
    while at < base_pool.len() {
        let Some(rel) = memchr::memchr(0, &base_pool[at..]) else {
            break;
        };
        if let Ok(text) = std::str::from_utf8(&base_pool[at..at + rel])
            && let Ok(off) = u32::try_from(at)
        {
            existing_index.entry(text).or_insert(off);
        }
        at += rel + 1;
    }

    let mut pool = base_pool.clone();
    let mut extra_index: HashMap<String, u32> = HashMap::default();

    let mut push = |text: &str| -> u32 {
        if text.is_empty() || text.as_bytes().contains(&0) {
            return NONE;
        }
        if let Some(&existing) = existing_index.get(text) {
            return existing;
        }
        if let Some(&existing) = extra_index.get(text) {
            return existing;
        }
        let Ok(offset) = u32::try_from(pool.len()) else {
            return NONE;
        };
        if pool
            .len()
            .checked_add(text.len())
            .and_then(|n| n.checked_add(1))
            .is_none_or(|end| end > u32::MAX as usize)
        {
            return NONE;
        }
        pool.extend_from_slice(text.as_bytes());
        pool.push(0);
        extra_index.insert(text.to_owned(), offset);
        offset
    };

    let chunk_rules: Vec<u32> = data.chunks.iter().map(|c| push(&c.rules)).collect();
    let dim_strings: Vec<(u32, u32)> = data
        .dimensions
        .iter()
        .map(|d| (push(&d.name), push(&d.value)))
        .collect();
    let count_rules: Vec<u32> = data
        .sanitizer_counts
        .iter()
        .map(|s| push(&s.rule))
        .collect();

    (Cow::Owned(pool), chunk_rules, dim_strings, count_rules)
}

pub(super) fn remap_stack(old_id: u32, old_to_dfs: Option<&[u32]>) -> u32 {
    if old_id == NONE {
        NONE
    } else if let Some(map) = old_to_dfs {
        map.get(old_id as usize).copied().unwrap_or(NONE)
    } else {
        old_id
    }
}
