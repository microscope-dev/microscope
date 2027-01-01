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
    Coding, NO_KEY_COLUMN, PageReader, SectionWriter, WHOLE_SECTION_GROUP, encode_dict_u64_iter,
    encode_varints, encode_varints_delta_i64_iter, encode_varints_iter, zigzag_encode,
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
    for (rows, row_bytes, extra_cols) in soa_codec_budget_entries(capture).into_iter().chain([
        (capture.frames.len(), FramesTable::ROW_BYTES, 10),
        (capture.stacks.len(), StacksTable::ROW_BYTES, 10),
        (
            capture.sample_ranges.len(),
            ThreadRangesTable::ROW_BYTES,
            10,
        ),
        (capture.samples.len(), SamplesTable::ROW_BYTES, 10),
        (capture.frame_symbols.len(), RangesTable::ROW_BYTES, 10),
        (capture.accounting.len(), AccountingTable::ROW_BYTES, 10),
        (
            capture.off_cpu_ranges.len(),
            ThreadRangesTable::ROW_BYTES,
            10,
        ),
        (capture.off_cpu.len(), OffCpuTable::ROW_BYTES, 10),
        (capture.syscalls.len(), SyscallsTable::ROW_BYTES, 28),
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
    ]) {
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

pub(super) fn round_interval_preserving_duration(
    start: i64,
    end: i64,
    unit: TimeUnit,
) -> (i64, i64) {
    if unit == TimeUnit::Ns {
        return (start, end);
    }
    match (start == UNSEEN, end == UNSEEN) {
        (true, true) => (UNSEEN, UNSEEN),
        (true, false) => (UNSEEN, unit.round_down(end)),
        (false, true) => (unit.round_down(start), UNSEEN),
        (false, false) => {
            let dur = end.saturating_sub(start).max(0);
            let new_s = unit.round_down(start);
            (new_s, new_s.saturating_add(dur))
        }
    }
}

fn round_intervals_preserving_duration(starts: &mut [i64], ends: &mut [i64], unit: TimeUnit) {
    for (s, e) in starts.iter_mut().zip(ends.iter_mut()) {
        (*s, *e) = round_interval_preserving_duration(*s, *e, unit);
    }
}

pub(super) fn round_zone_ranges_preserving_duration(
    starts: &mut [i64],
    ends: &mut [i64],
    ranges: &crate::capture::ZoneRangesTable,
    unit: TimeUnit,
) {
    if unit == TimeUnit::Ns {
        return;
    }
    let len = starts.len().min(ends.len());
    if ranges.is_empty() {
        round_intervals_preserving_duration(starts, ends, unit);
        return;
    }

    // Group ranges by thread and process in increasing depth order so child zones at depth `d`
    // inherit the exact left-shift of their enclosing parent zone at depth `d - 1`, preserving
    // parent-child containment, sibling non-overlap, exact ns durations, and idempotence.
    let mut by_thread: std::collections::BTreeMap<u32, Vec<(u32, usize, usize)>> =
        std::collections::BTreeMap::new();
    for range in ranges {
        let lo = (range.start as usize).min(len);
        let hi = lo.saturating_add(range.count as usize).min(len);
        by_thread
            .entry(range.thread)
            .or_default()
            .push((range.depth, lo, hi));
    }

    for mut thread_ranges in by_thread.into_values() {
        thread_ranges.sort_unstable_by_key(|&(depth, lo, _)| (depth, lo));
        let mut prev_depth: Option<u32> = None;
        let mut prev_parents: Vec<(i64, i64, i64)> = Vec::new();
        let mut cur_parents: Vec<(i64, i64, i64)> = Vec::new();

        let mut idx = 0;
        while idx < thread_ranges.len() {
            let depth = thread_ranges[idx].0;
            let use_parents = prev_depth.is_some_and(|pd| pd.saturating_add(1) == depth);
            if !use_parents {
                prev_parents.clear();
            }
            cur_parents.clear();
            let mut p_cursor = 0_usize;
            let mut prev_end: Option<i64> = None;
            while idx < thread_ranges.len() && thread_ranges[idx].0 == depth {
                let (_, lo, hi) = thread_ranges[idx];
                idx += 1;
                let (Some(s_slice), Some(e_slice)) = (starts.get_mut(lo..hi), ends.get_mut(lo..hi))
                else {
                    continue;
                };
                for (s_slot, e_slot) in s_slice.iter_mut().zip(e_slice.iter_mut()) {
                    let s = *s_slot;
                    let e = *e_slot;
                    if s == UNSEEN || e == UNSEEN {
                        let (rs, re) = round_interval_preserving_duration(s, e, unit);
                        *s_slot = rs;
                        *e_slot = re;
                        continue;
                    }
                    let dur = e.saturating_sub(s).max(0);
                    let mut parent_shift = None;
                    if use_parents {
                        while let Some(&(_, pe, _)) = prev_parents.get(p_cursor) {
                            if pe < e && pe <= s {
                                p_cursor += 1;
                            } else {
                                break;
                            }
                        }
                        if let Some(&(ps, pe, delta)) = prev_parents.get(p_cursor)
                            && ps <= s
                            && e <= pe
                        {
                            parent_shift = Some(delta);
                        }
                    }
                    let base_s = parent_shift
                        .map_or_else(|| unit.round_down(s), |delta| s.saturating_sub(delta));
                    let new_s = prev_end.map_or(base_s, |pe| base_s.max(pe));
                    let new_e = new_s.saturating_add(dur);
                    *s_slot = new_s;
                    *e_slot = new_e;
                    prev_end = Some(new_e);
                    cur_parents.push((s, e, s.saturating_sub(new_s)));
                }
            }
            std::mem::swap(&mut prev_parents, &mut cur_parents);
            prev_depth = Some(depth);
        }
    }
}

pub(super) fn round_off_cpu_preserving_duration(
    times: &mut [i64],
    durations: &[u64],
    ranges: &ThreadRangesTable,
    unit: TimeUnit,
) {
    if unit == TimeUnit::Ns {
        return;
    }
    let len = times.len().min(durations.len());
    let round_slice = |t_slice: &mut [i64], d_slice: &[u64]| {
        let mut prev_end: Option<i64> = None;
        for (t_slot, &dur) in t_slice.iter_mut().zip(d_slice.iter()) {
            let t = *t_slot;
            if t == UNSEEN {
                continue;
            }
            let mut new_s = unit.round_down(t);
            if let Some(pe) = prev_end {
                new_s = new_s.max(pe);
            }
            *t_slot = new_s;
            prev_end = Some(new_s.saturating_add_unsigned(dur));
        }
    };
    if ranges.is_empty() {
        if let (Some(ts), Some(ds)) = (times.get_mut(..len), durations.get(..len)) {
            round_slice(ts, ds);
        }
        return;
    }
    for range in ranges {
        let lo = (range.start as usize).min(len);
        let hi = lo.saturating_add(range.count as usize).min(len);
        if let (Some(ts), Some(ds)) = (times.get_mut(lo..hi), durations.get(lo..hi)) {
            round_slice(ts, ds);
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
    // Quantize interval start wall-clock timestamps to `unit` while preserving nanosecond
    // durations so sub-microsecond zones, syscalls, and off-CPU spans never collapse to 0 ns.
    // Within each `(thread, depth)` zone range, clamp each start to `prev_end` so sequential
    // sub-unit zones never overlap after rounding.
    round_zone_ranges_preserving_duration(
        &mut capture.zones.start,
        &mut capture.zones.end,
        &capture.zone_ranges,
        unit,
    );
    round_intervals_preserving_duration(
        &mut capture.syscalls.entered,
        &mut capture.syscalls.exited,
        unit,
    );
    transform_intervals(
        &mut capture.tasks.first_seen,
        &mut capture.tasks.last_seen,
        round,
    );
    transform_intervals(&mut capture.gaps.start, &mut capture.gaps.end, round);
    round_off_cpu_preserving_duration(
        &mut capture.off_cpu.time,
        &capture.off_cpu.duration,
        &capture.off_cpu_ranges,
        unit,
    );
    for col in [
        &mut capture.mappings.time,
        &mut capture.samples.time,
        &mut capture.plots.time,
        &mut capture.markers.time,
        &mut capture.task_waits.time,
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

#[must_use]
pub fn syscall_arg_count(abi: u8, number: u32) -> usize {
    Abi::from_code(abi)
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
        self.writer.add_u64_iter_smart(
            WHOLE_SECTION_GROUP,
            col,
            vals.iter().map(|&v| u64::from(v)),
            true,
        )
    }

    pub(super) fn u32_plain(&mut self, col: u8, vals: &[u32]) -> Result<(), ObjectError> {
        self.writer.add_u64_iter_smart(
            WHOLE_SECTION_GROUP,
            col,
            vals.iter().map(|&v| u64::from(v)),
            false,
        )
    }

    pub(super) fn u32_dict(&mut self, col: u8, vals: &[u32]) -> Result<(), ObjectError> {
        self.writer.add_column_owned(
            WHOLE_SECTION_GROUP,
            col,
            Coding::DictVarint,
            NO_KEY_COLUMN,
            encode_dict_u64_iter(vals.iter().map(|&v| u64::from(v))),
        )
    }

    pub(super) fn u8_plain(&mut self, col: u8, vals: &[u8]) -> Result<(), ObjectError> {
        self.writer.add_u64_iter_smart(
            WHOLE_SECTION_GROUP,
            col,
            vals.iter().map(|&v| u64::from(v)),
            false,
        )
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
        debug_assert_eq!(vals.len(), anchors.len());
        let encoded = encode_varints_iter(
            vals.iter()
                .zip(anchors)
                .map(|(&v, &a)| zigzag_encode(v.wrapping_sub(a).cast_signed())),
        );
        self.writer.add_column_owned(
            WHOLE_SECTION_GROUP,
            col,
            Coding::VarintRelative,
            key_col,
            encoded,
        )
    }

    pub(super) fn i64_zigzag_plain(&mut self, col: u8, vals: &[i64]) -> Result<(), ObjectError> {
        self.writer.add_u64_iter_smart(
            WHOLE_SECTION_GROUP,
            col,
            vals.iter().map(|&v| zigzag_encode(v)),
            false,
        )
    }

    pub(super) fn stack_delta(
        &mut self,
        col: u8,
        stacks: &[u32],
        old_to_dfs: Option<&[u32]>,
    ) -> Result<(), ObjectError> {
        self.writer.add_u64_iter_smart(
            WHOLE_SECTION_GROUP,
            col,
            stacks
                .iter()
                .map(|&s| u64::from(remap_stack(s, old_to_dfs))),
            true,
        )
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
        let encoded = encode_varints_delta_i64_iter(units.iter().copied(), self.base);
        self.writer.add_column_owned(
            WHOLE_SECTION_GROUP,
            col,
            Coding::VarintDelta,
            NO_KEY_COLUMN,
            encoded,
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
        debug_assert_eq!(ends.len(), anchor_units.len());
        let encoded = encode_varints_iter(ends.iter().zip(anchor_units).map(|(&e, &a)| {
            let eu = self.time_unit.to_units(e);
            zigzag_encode(eu.wrapping_sub(a))
        }));
        self.writer.add_column_owned(
            WHOLE_SECTION_GROUP,
            col,
            Coding::VarintRelative,
            key_col,
            encoded,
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
    let mut out = read_time_units_col(page, base_time, group, col, count)?;
    units_to_nanos_in_place(&mut out, time_unit);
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
    for &anchor in anchors_units {
        let raw = cursor.next_u64()?;
        let val = anchor.wrapping_add(super::codec::zigzag_decode(raw));
        out.push(time_unit.to_nanos(val));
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

super::columnar::define_columnar_codec! {
    soa
    settings_codec {
        section: SectionKind::Settings,
        table: SettingsTable,
        field: settings,
        budget_extra: 10,
        columns: [
            0 => key: str_delta,
            1 => value: str_delta,
        ]
    }
    modules_codec {
        section: SectionKind::Modules,
        table: ModulesTable,
        field: modules,
        budget_extra: 10,
        columns: [
            0 => path: str_delta,
            1 => build_id: str_delta,
            2 => digest: fixed_bytes_16,
            3 => size: u64_plain,
        ]
    }
    processes_codec {
        section: SectionKind::Processes,
        table: ProcessesTable,
        field: processes,
        timed: start,
        budget_extra: 10,
        columns: [
            0 => pid: u32_delta,
            1 => name: str_delta,
            2 => start: time_anchor,
            3 => end: time_rel(2, start),
        ]
    }
    threads_codec {
        section: SectionKind::Threads,
        table: ThreadsTable,
        field: threads,
        timed: start,
        budget_extra: 10,
        columns: [
            0 => process: u32_delta,
            1 => tid: u32_delta,
            2 => name: str_delta,
            3 => start: time_anchor,
            4 => end: time_rel(3, start),
        ]
    }
    mappings_codec {
        section: SectionKind::Mappings,
        table: MappingsTable,
        field: mappings,
        timed: time,
        budget_extra: 12,
        columns: [
            0 => process: u32_delta,
            1 => module: u32_delta,
            2 => start: u64_delta,
            3 => end: u64_rel(2, start),
            4 => file_offset: u64_plain,
            5 => bias: u64_delta,
            6 => time: time_delta,
        ]
    }
    lines_codec {
        section: SectionKind::Lines,
        table: LinesTable,
        field: lines,
        budget_extra: 10,
        columns: [
            0 => function: u32_delta,
            1 => file: str_delta,
            2 => number: u32_delta,
            3 => column: u32_plain,
        ]
    }
    functions_codec {
        section: SectionKind::Functions,
        table: FunctionsTable,
        field: functions,
        budget_extra: 10,
        columns: [
            0 => name: str_delta,
            1 => module: u32_delta,
            2 => file: str_delta,
            3 => line: u32_plain,
            4 => role: u8_plain,
        ]
    }
    sites_codec {
        section: SectionKind::Sites,
        table: SitesTable,
        field: sites,
        budget_extra: 10,
        columns: [
            0 => name: str_delta,
            1 => file: str_delta,
            2 => line: u32_plain,
            3 => module: u32_delta,
            4 => kind: u8_plain,
        ]
    }
    zones_codec {
        section: SectionKind::Zones,
        table: ZonesTable,
        field: zones,
        timed: start,
        budget_extra: 10,
        columns: [
            0 => start: time_anchor,
            1 => end: time_rel(0, start),
            2 => site: u32_dict,
            3 => flags: u32_plain,
            4 => value: str_delta,
        ]
    }
    zone_ranges_codec {
        section: SectionKind::ZoneRanges,
        table: ZoneRangesTable,
        field: zone_ranges,
        budget_extra: 10,
        columns: [
            0 => thread: u32_delta,
            1 => depth: u32_plain,
            2 => count: u32_plain,
        ],
        derived: [
            start: prefix_sum(count),
        ]
    }
    plots_codec {
        section: SectionKind::Plots,
        table: PlotsTable,
        field: plots,
        timed: time,
        budget_extra: 10,
        columns: [
            0 => time: time_delta,
            1 => value: u64_delta,
            2 => site: u32_dict,
            3 => thread: u32_delta,
        ]
    }
    markers_codec {
        section: SectionKind::Markers,
        table: MarkersTable,
        field: markers,
        timed: time,
        budget_extra: 10,
        columns: [
            0 => time: time_delta,
            1 => thread: u32_delta,
            2 => site: u32_dict,
            3 => text: str_delta,
            4 => kind: u8_plain,
        ]
    }
    tasks_codec {
        section: SectionKind::Tasks,
        table: TasksTable,
        field: tasks,
        timed: first_seen,
        budget_extra: 12,
        columns: [
            0 => runtime: str_delta,
            1 => number: u64_delta,
            2 => root: u32_delta,
            3 => labels: str_delta,
            4 => first_seen: time_anchor,
            5 => last_seen: time_rel(4, first_seen),
        ]
    }
    task_waits_codec {
        section: SectionKind::TaskWaits,
        table: TaskWaitsTable,
        field: task_waits,
        timed: time,
        budget_extra: 10,
        columns: [
            0 => time: time_delta,
            1 => weight: u64_plain,
            2 => task: u32_delta,
            3 => stack: stack_delta,
            4 => state: str_delta,
        ]
    }
    gaps_codec {
        section: SectionKind::Gaps,
        table: GapsTable,
        field: gaps,
        timed: start,
        budget_extra: 10,
        columns: [
            0 => start: time_anchor,
            1 => end: time_rel(0, start),
            2 => reason: u8_plain,
        ]
    }
    syscall_notes_codec {
        section: SectionKind::SyscallNotes,
        table: SyscallNotesTable,
        field: syscall_notes,
        timed: time,
        budget_extra: 16,
        columns: [
            0 => time: time_delta,
            1 => value: i64_zigzag_plain,
            2 => extra: u64_plain,
            3 => thread: u32_delta,
            4 => process: u32_delta,
            5 => text: str_delta,
            6 => stack: stack_delta,
            7 => blob_len: u32_plain,
            8 => calls: u32_delta,
            9 => kind: u8_plain,
            10 => flags: u8_plain,
        ],
        derived: [
            blob: fill_none,
        ]
    }
}
