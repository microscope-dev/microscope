//! Columnar `USCOPEOB v2` table decoders constructing native `SoA` [`Capture`]
//! tables directly from decoded columns.

use std::collections::BTreeMap;

use super::super::codec::{
    Coding, DecodeBudget, SectionReader, WHOLE_SECTION_GROUP, decode_bp_tree_budgeted,
    relative_decode_u64, zigzag_decode,
};
use super::super::{MAX_DECOMPRESSED_OBJECT_BYTES, ObjectError, RawSection, SectionKind, TimeUnit};
use super::decode_syscalls::{decode_syscall_blobs, decode_syscall_stats, decode_syscalls};
use super::{
    ChunkData, ChunkRow, DimensionRow, SanitizerCountRow, StringDecodeMap, TABLE_VERSION,
    prefix_sum_u32, read_delta_u64_col, read_relative_time_col, read_string_col, read_time_col,
    read_time_units_col, read_u8_col, read_u32_col, read_u64_col, units_to_nanos_in_place,
};
use crate::capture::Capture;
use crate::capture::records::{
    AccountingTable, FrameKind, FramesTable, FramesView, FunctionsTable, FunctionsView, GapsTable,
    LinesTable, LinesView, MappingsTable, MarkersTable, ModulesTable, ModulesView, NONE,
    OffCpuTable, PlotsTable, ProcessesTable, ProcessesView, RangesTable, RangesView, SamplesTable,
    SettingsTable, SitesTable, SitesView, StacksTable, StacksView, SyscallErrnosTable,
    SyscallNotesTable, TaskWaitsTable, TasksTable, ThreadRangesTable, ThreadsTable,
    ZoneRangesTable, ZonesTable,
};
use crate::image::{StrId, Strings};

pub(super) fn charge_rows<T>(r: &SectionReader<'_, '_>, rows: usize) -> Result<(), ObjectError> {
    r.charge(rows.saturating_mul(size_of::<T>()))
}

pub(super) fn open_table_section<'a, 'b>(
    bytes: &'a [u8],
    kind: SectionKind,
    budget: &'b DecodeBudget,
) -> Result<SectionReader<'a, 'b>, ObjectError> {
    let reader = SectionReader::open_budgeted(bytes, kind, budget)?;
    if reader.version != TABLE_VERSION {
        return Err(ObjectError::UnknownValue {
            what: "table section version",
            value: u64::from(reader.version),
        });
    }
    Ok(reader)
}

#[derive(Debug, Clone, Copy)]
pub struct SharedSymbols<'a> {
    pub strings: &'a [u8],
    pub modules: ModulesView<'a>,
    pub processes: ProcessesView<'a>,
    pub frames: FramesView<'a>,
    pub frame_symbols: RangesView<'a>,
    pub lines: LinesView<'a>,
    pub functions: FunctionsView<'a>,
    pub stacks: StacksView<'a>,
    pub sites: SitesView<'a>,
}

/// Shared symbols that passed [`crate::capture::validate_symbols`].
///
/// Includes their precomputed [`StringDecodeMap`] so chunks can decode against them without
/// copying or rescanning strings; see [`decode_event_bundle_lent`].
#[derive(Debug)]
pub struct CheckedSymbols<'a> {
    symbols: SharedSymbols<'a>,
    str_map: StringDecodeMap,
}

impl<'a> SharedSymbols<'a> {
    pub fn check(self) -> Result<CheckedSymbols<'a>, ObjectError> {
        crate::capture::validate_symbols(&self).map_err(ObjectError::Capture)?;
        let str_map = StringDecodeMap::from_pool(self.strings)?;
        Ok(CheckedSymbols {
            symbols: self,
            str_map,
        })
    }
}

impl<'a> CheckedSymbols<'a> {
    #[must_use]
    pub const fn get(&self) -> &SharedSymbols<'a> {
        &self.symbols
    }

    #[must_use]
    pub const fn str_map(&self) -> &StringDecodeMap {
        &self.str_map
    }

    #[must_use]
    pub fn into_str_map(self) -> StringDecodeMap {
        self.str_map
    }
}

pub fn decode_tables(sections: &[RawSection<'_>]) -> Result<ChunkData, ObjectError> {
    let budget = DecodeBudget::new(MAX_DECOMPRESSED_OBJECT_BYTES);
    decode_selected(sections, None, None, false, &budget, |_| true)
}

pub fn decode_tables_budgeted(
    sections: &[RawSection<'_>],
    max_bytes: usize,
) -> Result<ChunkData, ObjectError> {
    let budget = DecodeBudget::new(max_bytes);
    decode_selected(sections, None, None, false, &budget, |_| true)
}

pub fn decode_flame_tables(sections: &[RawSection<'_>]) -> Result<ChunkData, ObjectError> {
    let budget = DecodeBudget::new(MAX_DECOMPRESSED_OBJECT_BYTES);
    decode_selected(
        sections,
        None,
        None,
        false,
        &budget,
        SectionKind::needed_for_flame,
    )
}

pub fn decode_flame_tables_budgeted(
    sections: &[RawSection<'_>],
    max_bytes: usize,
) -> Result<ChunkData, ObjectError> {
    let budget = DecodeBudget::new(max_bytes);
    decode_selected(
        sections,
        None,
        None,
        false,
        &budget,
        SectionKind::needed_for_flame,
    )
}

#[derive(Debug, Default, Clone)]
pub struct FlameBundle {
    pub weight_unit: Option<String>,
    pub end_setting: Option<i64>,
    pub samples: SamplesTable,
    pub sample_events: Vec<u32>,
}

pub fn decode_flame_bundle(
    sections: &[RawSection<'_>],
    shared: &SharedSymbols<'_>,
    budget: &DecodeBudget,
) -> Result<FlameBundle, ObjectError> {
    let mut by_kind: BTreeMap<SectionKind, RawSection<'_>> = BTreeMap::new();
    for &sec in sections {
        if !matches!(
            sec.kind,
            SectionKind::Settings | SectionKind::SampleRanges | SectionKind::Samples
        ) {
            continue;
        }
        if by_kind.insert(sec.kind, sec).is_some() {
            return Err(ObjectError::Layout(format!(
                "duplicate section kind {:?}",
                sec.kind
            )));
        }
    }

    let mut weight_unit = None;
    let mut end_setting = None;
    if let Some(sec) = by_kind.get(&SectionKind::Settings) {
        if !crate::image::valid_pool(shared.strings, true) {
            return Err(ObjectError::Capture(
                "string pool is not NUL-terminated UTF-8".into(),
            ));
        }
        let str_map_owned = StringDecodeMap::from_pool(shared.strings)?;
        let str_map = &str_map_owned;
        let r = open_table_section(sec.bytes, SectionKind::Settings, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        let before = budget.remaining();
        let keys = read_string_col(&p, WHOLE_SECTION_GROUP, 0, n, str_map)?;
        let vals = read_string_col(&p, WHOLE_SECTION_GROUP, 1, n, str_map)?;
        let pool = Strings(shared.strings);
        for (k, v) in keys.into_iter().zip(vals) {
            if k != NONE
                && v != NONE
                && crate::image::valid_reference(shared.strings, k, true)
                && crate::image::valid_reference(shared.strings, v, true)
            {
                match pool.get(StrId(k)) {
                    "weight" => weight_unit = Some(pool.get(StrId(v)).to_owned()),
                    "end" => {
                        if let Ok(parsed) = pool.get(StrId(v)).parse::<i64>() {
                            end_setting = Some(parsed);
                        }
                    }
                    _ => {}
                }
            }
        }
        budget.release(before.saturating_sub(budget.remaining()));
    }

    let sample_ranges = if let Some(sec) = by_kind.get(&SectionKind::SampleRanges) {
        decode_thread_ranges(sec.bytes, SectionKind::SampleRanges, budget)?
    } else {
        ThreadRangesTable::new()
    };

    let (samples, sample_events) = if let Some(sec) = by_kind.get(&SectionKind::Samples) {
        let (decoded, events) = decode_samples_section(sec.bytes, &sample_ranges, false, budget)?;
        for &stack in &decoded.stack {
            if stack != NONE && (stack as usize) >= shared.stacks.len() {
                return Err(ObjectError::Capture("sample stack out of bounds".into()));
            }
        }
        (decoded, events)
    } else {
        (SamplesTable::new(), Vec::new())
    };

    Ok(FlameBundle {
        weight_unit,
        end_setting,
        samples,
        sample_events,
    })
}

pub fn decode_event_bundle(
    sections: &[RawSection<'_>],
    shared: &SharedSymbols<'_>,
    flame_only: bool,
) -> Result<ChunkData, ObjectError> {
    let budget = DecodeBudget::new(MAX_DECOMPRESSED_OBJECT_BYTES);
    decode_event_bundle_budgeted(sections, shared, flame_only, &budget)
}

pub fn decode_event_bundle_budgeted(
    sections: &[RawSection<'_>],
    shared: &SharedSymbols<'_>,
    flame_only: bool,
    budget: &DecodeBudget,
) -> Result<ChunkData, ObjectError> {
    if flame_only {
        decode_selected(
            sections,
            Some(shared),
            None,
            false,
            budget,
            SectionKind::needed_for_flame,
        )
    } else {
        decode_selected(sections, Some(shared), None, false, budget, |_| true)
    }
}

/// Decodes a bundle like [`decode_event_bundle_budgeted`] without copying `shared` into it.
pub fn decode_event_bundle_lent(
    sections: &[RawSection<'_>],
    shared: &CheckedSymbols<'_>,
    budget: &DecodeBudget,
) -> Result<ChunkData, ObjectError> {
    decode_selected(
        sections,
        Some(&shared.symbols),
        Some(&shared.str_map),
        true,
        budget,
        |_| true,
    )
}

/// Decodes a lent event bundle reusing a `StringDecodeMap` produced by an earlier
/// [`SharedSymbols::check`] call on the same validated tables.
pub fn decode_event_bundle_lent_with_str_map(
    sections: &[RawSection<'_>],
    shared: &SharedSymbols<'_>,
    str_map: &StringDecodeMap,
    budget: &DecodeBudget,
) -> Result<ChunkData, ObjectError> {
    decode_selected(sections, Some(shared), Some(str_map), true, budget, |_| {
        true
    })
}

/// Tracks per-thread range boundaries so delta-encoded timestamps reset to
/// `base_time` at each thread's start instead of encoding large backward jumps.
struct ResetCursor<'a> {
    starts: &'a [u32],
    counts: &'a [u32],
    idx: usize,
    next_reset: usize,
}

impl<'a> ResetCursor<'a> {
    fn new(ranges: &'a ThreadRangesTable, total_rows: usize) -> Result<Self, ObjectError> {
        let mut running = 0_usize;
        for (&start, &count) in ranges.start.iter().zip(&ranges.count) {
            let start = start as usize;
            let count = count as usize;
            if start != running || start.saturating_add(count) > total_rows {
                return Err(ObjectError::Layout(
                    "thread ranges do not tile event table".into(),
                ));
            }
            running += count;
        }
        if running != total_rows {
            return Err(ObjectError::Layout(
                "thread ranges do not cover event table".into(),
            ));
        }
        let mut cursor = Self {
            starts: &ranges.start,
            counts: &ranges.count,
            idx: 0,
            next_reset: usize::MAX,
        };
        cursor.advance_next();
        Ok(cursor)
    }

    fn advance_next(&mut self) {
        while let (Some(&start), Some(&count)) =
            (self.starts.get(self.idx), self.counts.get(self.idx))
        {
            self.idx += 1;
            if count > 0 {
                self.next_reset = start as usize;
                return;
            }
        }
        self.next_reset = usize::MAX;
    }

    fn is_reset(&mut self, row: usize) -> bool {
        if row == self.next_reset {
            self.advance_next();
            true
        } else {
            false
        }
    }
}

const CHUNK: usize = 512;

fn decode_samples_section(
    bytes: &[u8],
    sample_ranges: &ThreadRangesTable,
    keep_tasks: bool,
    budget: &DecodeBudget,
) -> Result<(SamplesTable, Vec<u32>), ObjectError> {
    let reader = open_table_section(bytes, SectionKind::Samples, budget)?;
    let total = reader.rows as usize;
    reader.charge(total.saturating_mul(SamplesTable::ROW_BYTES))?;
    let mut samples = SamplesTable::with_capacity(total);
    let mut sample_events: Vec<u32> = Vec::new();
    let mut charged_events = false;
    let mut resets_opt: Option<ResetCursor<'_>> = None;
    let mut global_offset = 0_usize;

    let mut t_buf = [0_u64; CHUNK];
    let mut w_buf = [0_u64; CHUNK];
    let mut s_buf = [0_u32; CHUNK];
    let mut k_buf = [0_u32; CHUNK];
    let mut e_buf = [0_u32; CHUNK];

    for page_idx in 0..reader.page_count() {
        let page = reader.read_page(page_idx)?;
        let rows = page.rows as usize;
        let use_reset = page.optional_column(WHOLE_SECTION_GROUP, 4).is_some();
        if use_reset && resets_opt.is_none() {
            resets_opt = Some(ResetCursor::new(sample_ranges, total)?);
        }
        let mut time_cur = page.column(WHOLE_SECTION_GROUP, 0)?.cursor(rows, false)?;
        let mut weight_cur = page.column(WHOLE_SECTION_GROUP, 1)?.cursor(rows, true)?;
        let mut stack_cur = page.column(WHOLE_SECTION_GROUP, 2)?.cursor(rows, true)?;
        let mut task_cur = page.column(WHOLE_SECTION_GROUP, 3)?.cursor(rows, true)?;
        let mut event_cur = page
            .optional_column(WHOLE_SECTION_GROUP, 5)
            .map(|col| col.cursor(rows, true))
            .transpose()?;
        if event_cur.is_some() && !charged_events {
            charge_rows::<u32>(&reader, total)?;
            charged_events = true;
            sample_events.reserve(total);
            if global_offset > 0 {
                sample_events.resize(global_offset, 0);
            }
        }

        let mut prev = reader.base_time;
        let mut offset = 0_usize;
        while offset < rows {
            let step = (rows - offset).min(CHUNK);
            time_cur.fill_u64(&mut t_buf[..step])?;
            weight_cur.fill_u64(&mut w_buf[..step])?;
            stack_cur.fill_u32(&mut s_buf[..step])?;
            task_cur.fill_u32(&mut k_buf[..step])?;
            if let Some(cur) = event_cur.as_mut() {
                cur.fill_u32(&mut e_buf[..step])?;
            }
            for idx in 0..step {
                let row_idx = offset + idx;
                let global_idx = global_offset + row_idx;
                let range_reset = resets_opt
                    .as_mut()
                    .is_some_and(|cursor| cursor.is_reset(global_idx));
                let anchor = if row_idx == 0 || range_reset {
                    reader.base_time
                } else {
                    prev
                };
                let time_val = anchor.wrapping_add(zigzag_decode(t_buf[idx]));
                prev = time_val;
                samples.time.push(reader.time_unit.to_nanos(time_val));
                samples.weight.push(w_buf[idx]);
                samples.stack.push(s_buf[idx]);
                samples
                    .task
                    .push(if keep_tasks { k_buf[idx] } else { NONE });
                if event_cur.is_some() {
                    sample_events.push(e_buf[idx]);
                } else if !sample_events.is_empty() {
                    sample_events.push(0);
                }
            }
            offset += step;
        }
        time_cur.finish()?;
        weight_cur.finish()?;
        stack_cur.finish()?;
        task_cur.finish()?;
        if let Some(cur) = event_cur {
            cur.finish()?;
        }
        global_offset += rows;
    }
    Ok((samples, sample_events))
}

fn decode_off_cpu_section(
    bytes: &[u8],
    off_cpu_ranges: &ThreadRangesTable,
    budget: &DecodeBudget,
) -> Result<OffCpuTable, ObjectError> {
    let r = open_table_section(bytes, SectionKind::OffCpu, budget)?;
    let total = r.rows as usize;
    r.charge(total.saturating_mul(OffCpuTable::ROW_BYTES))?;
    let mut off_cpu = OffCpuTable::with_capacity(total);
    let mut resets_opt: Option<ResetCursor<'_>> = None;
    let mut global_offset = 0_usize;
    let unit_nanos = r.time_unit.nanos().cast_unsigned();
    let mut gap_buf = [0_u64; CHUNK];
    let mut dur_buf = [0_u64; CHUNK];
    let mut packed_buf = [0_u8; CHUNK];

    for page_idx in 0..r.page_count() {
        let p = r.read_page(page_idx)?;
        let n = p.rows as usize;
        let use_reset = p.optional_column(WHOLE_SECTION_GROUP, 3).is_some();
        if use_reset && resets_opt.is_none() {
            resets_opt = Some(ResetCursor::new(off_cpu_ranges, total)?);
        }
        let mut gap_cur = p.column(WHOLE_SECTION_GROUP, 0)?.cursor(n, false)?;
        let mut dur_cur = p.column(WHOLE_SECTION_GROUP, 1)?.cursor(n, false)?;
        let mut packed_cur = p.column(WHOLE_SECTION_GROUP, 2)?.cursor(n, true)?;

        let mut prev_end = r.base_time;
        let mut offset = 0_usize;
        while offset < n {
            let step = (n - offset).min(CHUNK);
            gap_cur.fill_u64(&mut gap_buf[..step])?;
            dur_cur.fill_u64(&mut dur_buf[..step])?;
            packed_cur.fill_u8(&mut packed_buf[..step])?;
            for j in 0..step {
                let i = offset + j;
                let global_idx = global_offset + i;
                let range_reset = resets_opt
                    .as_mut()
                    .is_some_and(|cursor| cursor.is_reset(global_idx));
                let anchor = if i == 0 || range_reset {
                    r.base_time
                } else {
                    prev_end
                };
                let gap = zigzag_decode(gap_buf[j]);
                let dur = dur_buf[j];
                let start = anchor.wrapping_add(gap);
                prev_end = start.saturating_add_unsigned(dur);
                let byte = packed_buf[j];
                off_cpu.time.push(r.time_unit.to_nanos(start));
                off_cpu.duration.push(dur.saturating_mul(unit_nanos));
                off_cpu.preempted.push(byte & 1);
                off_cpu.flags.push(byte >> 1);
            }
            offset += step;
        }
        gap_cur.finish()?;
        dur_cur.finish()?;
        packed_cur.finish()?;
        global_offset += n;
    }
    Ok(off_cpu)
}

fn index_sections<'a>(
    sections: &[RawSection<'a>],
    shared: Option<&SharedSymbols<'_>>,
    include: impl Fn(SectionKind) -> bool,
) -> Result<BTreeMap<SectionKind, RawSection<'a>>, ObjectError> {
    let mut by_kind: BTreeMap<SectionKind, RawSection<'a>> = BTreeMap::new();
    for &sec in sections {
        if !include(sec.kind) {
            continue;
        }
        if shared.is_some()
            && matches!(
                sec.kind,
                SectionKind::Strings
                    | SectionKind::Modules
                    | SectionKind::Frames
                    | SectionKind::FrameSymbols
                    | SectionKind::Lines
                    | SectionKind::Functions
                    | SectionKind::Stacks
                    | SectionKind::Sites
            )
        {
            return Err(ObjectError::Layout(format!(
                "event bundle must not contain shared symbol section {:?}",
                sec.kind
            )));
        }
        if by_kind.insert(sec.kind, sec).is_some() {
            return Err(ObjectError::Layout(format!(
                "duplicate section kind {:?}",
                sec.kind
            )));
        }
    }
    Ok(by_kind)
}

fn init_shared_or_strings(
    by_kind: &BTreeMap<SectionKind, RawSection<'_>>,
    shared: Option<&SharedSymbols<'_>>,
    lend: bool,
    budget: &DecodeBudget,
    capture: &mut Capture,
) -> Result<Option<BTreeMap<u32, u32>>, ObjectError> {
    if let Some(sym) = shared {
        let shared_bytes = sym
            .strings
            .len()
            .saturating_add(sym.modules.len().saturating_mul(ModulesTable::ROW_BYTES))
            .saturating_add(sym.frames.len().saturating_mul(FramesTable::ROW_BYTES))
            .saturating_add(
                sym.frame_symbols
                    .len()
                    .saturating_mul(RangesTable::ROW_BYTES),
            )
            .saturating_add(sym.lines.len().saturating_mul(LinesTable::ROW_BYTES))
            .saturating_add(
                sym.functions
                    .len()
                    .saturating_mul(FunctionsTable::ROW_BYTES),
            )
            .saturating_add(sym.stacks.len().saturating_mul(StacksTable::ROW_BYTES))
            .saturating_add(sym.sites.len().saturating_mul(SitesTable::ROW_BYTES));
        if !lend {
            budget.take(shared_bytes)?;
            capture.strings.extend_from_slice(sym.strings);
            capture.modules = sym.modules.to_owned_table();
            capture.frames = sym.frames.to_owned_table();
            capture.frame_symbols = sym.frame_symbols.to_owned_table();
            capture.lines = sym.lines.to_owned_table();
            capture.functions = sym.functions.to_owned_table();
            capture.stacks = sym.stacks.to_owned_table();
            capture.sites = sym.sites.to_owned_table();
        }

        if let Some(sec) = by_kind.get(&SectionKind::Processes) {
            let mut remap = BTreeMap::new();
            let r = open_table_section(sec.bytes, SectionKind::Processes, budget)?;
            let n = r.rows as usize;
            r.charge(n.saturating_mul(ProcessesTable::ROW_BYTES))?;
            let p = r.read_single_page()?;
            let shared_ids = read_u32_col(&p, WHOLE_SECTION_GROUP, 0, n)?;
            capture.processes.reserve(n);
            for sid in shared_ids {
                let proc_rec = sym.processes.get(sid as usize).ok_or_else(|| {
                    ObjectError::Layout("bundle process index out of shared range".into())
                })?;
                let local_id = u32::try_from(capture.processes.len())
                    .map_err(|_| ObjectError::Limit("process count exceeds u32"))?;
                capture.processes.push(proc_rec);
                remap.entry(sid).or_insert(local_id);
            }
            return Ok(Some(remap));
        }
        budget.take(
            sym.processes
                .len()
                .saturating_mul(ProcessesTable::ROW_BYTES),
        )?;
        capture.processes = sym.processes.to_owned_table();
    } else if let Some(sec) = by_kind.get(&SectionKind::Strings) {
        let r = open_table_section(sec.bytes, SectionKind::Strings, budget)?;
        for page_idx in 0..r.page_count() {
            let p = r.read_page(page_idx)?;
            let col = p.column(WHOLE_SECTION_GROUP, 0)?;
            if col.coding != Coding::Bytes {
                return Err(ObjectError::Layout(
                    "strings column must use Bytes coding".into(),
                ));
            }
            budget.take(col.data.len())?;
            capture.strings.extend_from_slice(col.data);
        }
    }
    Ok(None)
}

fn decode_process_and_module_tables(
    by_kind: &BTreeMap<SectionKind, RawSection<'_>>,
    has_shared: bool,
    str_map: &StringDecodeMap,
    budget: &DecodeBudget,
    capture: &mut Capture,
) -> Result<(), ObjectError> {
    if let Some(sec) = by_kind.get(&SectionKind::Settings) {
        let r = open_table_section(sec.bytes, SectionKind::Settings, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        capture.settings = SettingsTable {
            key: read_string_col(&p, WHOLE_SECTION_GROUP, 0, n, str_map)?,
            value: read_string_col(&p, WHOLE_SECTION_GROUP, 1, n, str_map)?,
        };
    }

    if let Some(sec) = by_kind.get(&SectionKind::Modules) {
        let r = open_table_section(sec.bytes, SectionKind::Modules, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        let path = read_string_col(&p, WHOLE_SECTION_GROUP, 0, n, str_map)?;
        let build_id = read_string_col(&p, WHOLE_SECTION_GROUP, 1, n, str_map)?;
        let digest_bytes = p.column(WHOLE_SECTION_GROUP, 2)?.data;
        if digest_bytes.len() != n.saturating_mul(16) {
            return Err(ObjectError::Layout(
                "module digest column length mismatch".into(),
            ));
        }
        charge_rows::<[u8; 16]>(&r, n)?;
        let digest: Vec<[u8; 16]> = digest_bytes
            .as_chunks::<16>()
            .0
            .iter()
            .map(|c| {
                let mut arr = [0_u8; 16];
                arr.copy_from_slice(c);
                arr
            })
            .collect();
        let size = read_delta_u64_col(&p, WHOLE_SECTION_GROUP, 3, n)?;
        capture.modules = ModulesTable {
            path,
            build_id,
            digest,
            size,
        };
    }

    if !has_shared && let Some(sec) = by_kind.get(&SectionKind::Processes) {
        let r = open_table_section(sec.bytes, SectionKind::Processes, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        let pid = read_u32_col(&p, WHOLE_SECTION_GROUP, 0, n)?;
        let name = read_string_col(&p, WHOLE_SECTION_GROUP, 1, n, str_map)?;
        let mut start = read_time_units_col(&p, r.base_time, WHOLE_SECTION_GROUP, 2, n)?;
        let end = read_relative_time_col(&p, r.time_unit, WHOLE_SECTION_GROUP, 3, &start)?;
        units_to_nanos_in_place(&mut start, r.time_unit);
        capture.processes = ProcessesTable {
            pid,
            name,
            start,
            end,
        };
    }

    if let Some(sec) = by_kind.get(&SectionKind::Threads) {
        let r = open_table_section(sec.bytes, SectionKind::Threads, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        let process = read_u32_col(&p, WHOLE_SECTION_GROUP, 0, n)?;
        let tid = read_u32_col(&p, WHOLE_SECTION_GROUP, 1, n)?;
        let name = read_string_col(&p, WHOLE_SECTION_GROUP, 2, n, str_map)?;
        let mut start = read_time_units_col(&p, r.base_time, WHOLE_SECTION_GROUP, 3, n)?;
        let end = read_relative_time_col(&p, r.time_unit, WHOLE_SECTION_GROUP, 4, &start)?;
        units_to_nanos_in_place(&mut start, r.time_unit);
        capture.threads = ThreadsTable {
            process,
            tid,
            name,
            start,
            end,
        };
    }

    if let Some(sec) = by_kind.get(&SectionKind::Mappings) {
        let r = open_table_section(sec.bytes, SectionKind::Mappings, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        let process = read_u32_col(&p, WHOLE_SECTION_GROUP, 0, n)?;
        let module = read_u32_col(&p, WHOLE_SECTION_GROUP, 1, n)?;
        let start = read_delta_u64_col(&p, WHOLE_SECTION_GROUP, 2, n)?;
        let ends_raw = read_u64_col(&p, WHOLE_SECTION_GROUP, 3, n)?;
        charge_rows::<u64>(&r, n)?;
        let end = relative_decode_u64(&ends_raw, &start)?;
        let file_offset = read_delta_u64_col(&p, WHOLE_SECTION_GROUP, 4, n)?;
        let bias = read_delta_u64_col(&p, WHOLE_SECTION_GROUP, 5, n)?;
        let time = read_time_col(&p, r.time_unit, r.base_time, WHOLE_SECTION_GROUP, 6, n)?;
        capture.mappings = MappingsTable {
            process,
            module,
            start,
            end,
            file_offset,
            bias,
            time,
        };
    }
    Ok(())
}

fn decode_symbol_tables(
    by_kind: &BTreeMap<SectionKind, RawSection<'_>>,
    str_map: &StringDecodeMap,
    budget: &DecodeBudget,
    capture: &mut Capture,
) -> Result<(), ObjectError> {
    if let Some(sec) = by_kind.get(&SectionKind::Frames) {
        let r = open_table_section(sec.bytes, SectionKind::Frames, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        let mut address = read_delta_u64_col(&p, WHOLE_SECTION_GROUP, 0, n)?;
        let module = read_u32_col(&p, WHOLE_SECTION_GROUP, 1, n)?;
        let kind = read_u8_col(&p, WHOLE_SECTION_GROUP, 2, n)?;
        let role = read_u8_col(&p, WHOLE_SECTION_GROUP, 3, n)?;
        for (addr, &k) in address.iter_mut().zip(&kind) {
            if FrameKind::from_number(k).is_some_and(FrameKind::named) {
                *addr = u64::from(str_map.decode_ref(*addr)?);
            }
        }
        capture.frames = FramesTable {
            address,
            module,
            kind,
            role,
        };
    }

    if let Some(sec) = by_kind.get(&SectionKind::Stacks) {
        let r = open_table_section(sec.bytes, SectionKind::Stacks, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        let col0 = p.column(WHOLE_SECTION_GROUP, 0)?;
        if col0.coding != Coding::BpTree {
            return Err(ObjectError::Layout(
                "stacks topology column must use BpTree coding".into(),
            ));
        }
        let parent = decode_bp_tree_budgeted(col0.data, n, Some(budget))?;
        let frame = read_u32_col(&p, WHOLE_SECTION_GROUP, 1, n)?;
        capture.stacks = StacksTable { parent, frame };
    }

    if let Some(sec) = by_kind.get(&SectionKind::FrameSymbols) {
        let r = open_table_section(sec.bytes, SectionKind::FrameSymbols, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        let count = read_u32_col(&p, WHOLE_SECTION_GROUP, 0, n)?;
        let start = if p.optional_column(WHOLE_SECTION_GROUP, 1).is_some() {
            read_u32_col(&p, WHOLE_SECTION_GROUP, 1, n)?
        } else {
            charge_rows::<u32>(&r, n)?;
            prefix_sum_u32(&count)
        };
        capture.frame_symbols = RangesTable { start, count };
    }

    if let Some(sec) = by_kind.get(&SectionKind::Lines) {
        let r = open_table_section(sec.bytes, SectionKind::Lines, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        capture.lines = LinesTable {
            function: read_u32_col(&p, WHOLE_SECTION_GROUP, 0, n)?,
            file: read_string_col(&p, WHOLE_SECTION_GROUP, 1, n, str_map)?,
            number: read_u32_col(&p, WHOLE_SECTION_GROUP, 2, n)?,
            column: read_u32_col(&p, WHOLE_SECTION_GROUP, 3, n)?,
        };
    }

    if let Some(sec) = by_kind.get(&SectionKind::Functions) {
        let r = open_table_section(sec.bytes, SectionKind::Functions, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        capture.functions = FunctionsTable {
            name: read_string_col(&p, WHOLE_SECTION_GROUP, 0, n, str_map)?,
            module: read_u32_col(&p, WHOLE_SECTION_GROUP, 1, n)?,
            file: read_string_col(&p, WHOLE_SECTION_GROUP, 2, n, str_map)?,
            line: read_u32_col(&p, WHOLE_SECTION_GROUP, 3, n)?,
            role: read_u8_col(&p, WHOLE_SECTION_GROUP, 4, n)?,
        };
    }

    if let Some(sec) = by_kind.get(&SectionKind::Sites) {
        let r = open_table_section(sec.bytes, SectionKind::Sites, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        capture.sites = SitesTable {
            name: read_string_col(&p, WHOLE_SECTION_GROUP, 0, n, str_map)?,
            file: read_string_col(&p, WHOLE_SECTION_GROUP, 1, n, str_map)?,
            line: read_u32_col(&p, WHOLE_SECTION_GROUP, 2, n)?,
            module: read_u32_col(&p, WHOLE_SECTION_GROUP, 3, n)?,
            kind: read_u8_col(&p, WHOLE_SECTION_GROUP, 4, n)?,
        };
    }
    Ok(())
}

fn decode_sampling_and_zone_tables(
    by_kind: &BTreeMap<SectionKind, RawSection<'_>>,
    keep_tasks: bool,
    str_map: &StringDecodeMap,
    budget: &DecodeBudget,
    capture: &mut Capture,
) -> Result<(), ObjectError> {
    if let Some(sec) = by_kind.get(&SectionKind::SampleRanges) {
        capture.sample_ranges = decode_thread_ranges(sec.bytes, SectionKind::SampleRanges, budget)?;
    }

    if let Some(sec) = by_kind.get(&SectionKind::Samples) {
        let (samples, sample_events) =
            decode_samples_section(sec.bytes, &capture.sample_ranges, keep_tasks, budget)?;
        capture.samples = samples;
        capture.sample_events = sample_events;
    }

    if let Some(sec) = by_kind.get(&SectionKind::Accounting) {
        let r = open_table_section(sec.bytes, SectionKind::Accounting, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        capture.accounting = AccountingTable {
            kind: read_u32_col(&p, WHOLE_SECTION_GROUP, 0, n)?,
            value: read_delta_u64_col(&p, WHOLE_SECTION_GROUP, 1, n)?,
        };
    }

    if let Some(sec) = by_kind.get(&SectionKind::OffCpuRanges) {
        capture.off_cpu_ranges =
            decode_thread_ranges(sec.bytes, SectionKind::OffCpuRanges, budget)?;
    }

    if let Some(sec) = by_kind.get(&SectionKind::OffCpu) {
        capture.off_cpu = decode_off_cpu_section(sec.bytes, &capture.off_cpu_ranges, budget)?;
    }

    if let Some(sec) = by_kind.get(&SectionKind::Zones) {
        let r = open_table_section(sec.bytes, SectionKind::Zones, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        let mut start = read_time_units_col(&p, r.base_time, WHOLE_SECTION_GROUP, 0, n)?;
        let end = read_relative_time_col(&p, r.time_unit, WHOLE_SECTION_GROUP, 1, &start)?;
        units_to_nanos_in_place(&mut start, r.time_unit);
        capture.zones = ZonesTable {
            start,
            end,
            site: read_u32_col(&p, WHOLE_SECTION_GROUP, 2, n)?,
            flags: read_u32_col(&p, WHOLE_SECTION_GROUP, 3, n)?,
            value: read_string_col(&p, WHOLE_SECTION_GROUP, 4, n, str_map)?,
        };
    }

    if let Some(sec) = by_kind.get(&SectionKind::ZoneRanges) {
        let r = open_table_section(sec.bytes, SectionKind::ZoneRanges, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        let thread = read_u32_col(&p, WHOLE_SECTION_GROUP, 0, n)?;
        let depth = read_u32_col(&p, WHOLE_SECTION_GROUP, 1, n)?;
        let count = read_u32_col(&p, WHOLE_SECTION_GROUP, 2, n)?;
        charge_rows::<u32>(&r, n)?;
        let start = prefix_sum_u32(&count);
        capture.zone_ranges = ZoneRangesTable {
            thread,
            depth,
            start,
            count,
        };
    }
    Ok(())
}

fn decode_telemetry_and_task_tables(
    by_kind: &BTreeMap<SectionKind, RawSection<'_>>,
    str_map: &StringDecodeMap,
    budget: &DecodeBudget,
    capture: &mut Capture,
) -> Result<(), ObjectError> {
    if let Some(sec) = by_kind.get(&SectionKind::Plots) {
        let r = open_table_section(sec.bytes, SectionKind::Plots, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        capture.plots = PlotsTable {
            time: read_time_col(&p, r.time_unit, r.base_time, WHOLE_SECTION_GROUP, 0, n)?,
            value: read_delta_u64_col(&p, WHOLE_SECTION_GROUP, 1, n)?,
            site: read_u32_col(&p, WHOLE_SECTION_GROUP, 2, n)?,
            thread: read_u32_col(&p, WHOLE_SECTION_GROUP, 3, n)?,
        };
    }

    if let Some(sec) = by_kind.get(&SectionKind::Markers) {
        let r = open_table_section(sec.bytes, SectionKind::Markers, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        capture.markers = MarkersTable {
            time: read_time_col(&p, r.time_unit, r.base_time, WHOLE_SECTION_GROUP, 0, n)?,
            thread: read_u32_col(&p, WHOLE_SECTION_GROUP, 1, n)?,
            site: read_u32_col(&p, WHOLE_SECTION_GROUP, 2, n)?,
            text: read_string_col(&p, WHOLE_SECTION_GROUP, 3, n, str_map)?,
            kind: read_u8_col(&p, WHOLE_SECTION_GROUP, 4, n)?,
        };
    }

    if let Some(sec) = by_kind.get(&SectionKind::Tasks) {
        let r = open_table_section(sec.bytes, SectionKind::Tasks, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        let runtime = read_string_col(&p, WHOLE_SECTION_GROUP, 0, n, str_map)?;
        let number = read_delta_u64_col(&p, WHOLE_SECTION_GROUP, 1, n)?;
        let root = read_u32_col(&p, WHOLE_SECTION_GROUP, 2, n)?;
        let labels = read_string_col(&p, WHOLE_SECTION_GROUP, 3, n, str_map)?;
        let mut first_seen = read_time_units_col(&p, r.base_time, WHOLE_SECTION_GROUP, 4, n)?;
        let last_seen =
            read_relative_time_col(&p, r.time_unit, WHOLE_SECTION_GROUP, 5, &first_seen)?;
        units_to_nanos_in_place(&mut first_seen, r.time_unit);
        capture.tasks = TasksTable {
            runtime,
            number,
            root,
            labels,
            first_seen,
            last_seen,
        };
    }

    if let Some(sec) = by_kind.get(&SectionKind::TaskWaits) {
        let r = open_table_section(sec.bytes, SectionKind::TaskWaits, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        capture.task_waits = TaskWaitsTable {
            time: read_time_col(&p, r.time_unit, r.base_time, WHOLE_SECTION_GROUP, 0, n)?,
            weight: read_delta_u64_col(&p, WHOLE_SECTION_GROUP, 1, n)?,
            task: read_u32_col(&p, WHOLE_SECTION_GROUP, 2, n)?,
            stack: read_u32_col(&p, WHOLE_SECTION_GROUP, 3, n)?,
            state: read_string_col(&p, WHOLE_SECTION_GROUP, 4, n, str_map)?,
        };
    }

    if let Some(sec) = by_kind.get(&SectionKind::Gaps) {
        let r = open_table_section(sec.bytes, SectionKind::Gaps, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        let mut start = read_time_units_col(&p, r.base_time, WHOLE_SECTION_GROUP, 0, n)?;
        let end = read_relative_time_col(&p, r.time_unit, WHOLE_SECTION_GROUP, 1, &start)?;
        units_to_nanos_in_place(&mut start, r.time_unit);
        capture.gaps = GapsTable {
            start,
            end,
            reason: read_u8_col(&p, WHOLE_SECTION_GROUP, 2, n)?,
        };
    }
    Ok(())
}

fn decode_syscall_tables(
    by_kind: &BTreeMap<SectionKind, RawSection<'_>>,
    str_map: &StringDecodeMap,
    budget: &DecodeBudget,
    capture: &mut Capture,
) -> Result<(), ObjectError> {
    if let Some(sec) = by_kind.get(&SectionKind::Syscalls) {
        capture.syscalls = decode_syscalls(sec.bytes, budget)?;
    }

    if let Some(sec) = by_kind.get(&SectionKind::SyscallNotes) {
        let r = open_table_section(sec.bytes, SectionKind::SyscallNotes, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        let time = read_time_col(&p, r.time_unit, r.base_time, WHOLE_SECTION_GROUP, 0, n)?;
        let values = read_u64_col(&p, WHOLE_SECTION_GROUP, 1, n)?;
        let value: Vec<i64> = values.into_iter().map(zigzag_decode).collect();
        let extra = read_delta_u64_col(&p, WHOLE_SECTION_GROUP, 2, n)?;
        let thread = read_u32_col(&p, WHOLE_SECTION_GROUP, 3, n)?;
        let process = read_u32_col(&p, WHOLE_SECTION_GROUP, 4, n)?;
        let text = read_string_col(&p, WHOLE_SECTION_GROUP, 5, n, str_map)?;
        let stack = read_u32_col(&p, WHOLE_SECTION_GROUP, 6, n)?;
        let blob_len = read_u32_col(&p, WHOLE_SECTION_GROUP, 7, n)?;
        let calls = read_u32_col(&p, WHOLE_SECTION_GROUP, 8, n)?;
        let kind = read_u8_col(&p, WHOLE_SECTION_GROUP, 9, n)?;
        let flags = read_u8_col(&p, WHOLE_SECTION_GROUP, 10, n)?;
        charge_rows::<u32>(&r, n)?;
        capture.syscall_notes = SyscallNotesTable {
            time,
            value,
            extra,
            thread,
            process,
            text,
            stack,
            blob: vec![NONE; n],
            blob_len,
            calls,
            kind,
            flags,
        };
    }

    if let Some(sec) = by_kind.get(&SectionKind::SyscallBlobs) {
        decode_syscall_blobs(sec.bytes, capture, budget)?;
    }

    if let Some(sec) = by_kind.get(&SectionKind::SyscallStats) {
        capture.syscall_stats = decode_syscall_stats(sec.bytes, budget)?;
    }

    if let Some(sec) = by_kind.get(&SectionKind::SyscallErrnos) {
        let r = open_table_section(sec.bytes, SectionKind::SyscallErrnos, budget)?;
        let n = r.rows as usize;
        let p = r.read_single_page()?;
        let count = read_delta_u64_col(&p, WHOLE_SECTION_GROUP, 0, n)?;
        let raw_errnos = read_delta_u64_col(&p, WHOLE_SECTION_GROUP, 1, n)?;
        let errno = raw_errnos
            .into_iter()
            .map(|e| u16::try_from(e).map_err(|_| ObjectError::Layout("errno exceeds u16".into())))
            .collect::<Result<Vec<_>, _>>()?;
        capture.syscall_errnos = SyscallErrnosTable { count, errno };
    }
    Ok(())
}

fn remap_bundle_processes(
    proc_remap: &BTreeMap<u32, u32>,
    capture: &mut Capture,
    dimensions: &mut [DimensionRow],
) -> Result<(), ObjectError> {
    let remap_proc = |id: u32| -> Result<u32, ObjectError> {
        if id == NONE {
            return Ok(NONE);
        }
        proc_remap.get(&id).copied().ok_or_else(|| {
            ObjectError::Layout("bundle row references process outside bundle process set".into())
        })
    };
    for col in [
        &mut capture.threads.process,
        &mut capture.mappings.process,
        &mut capture.syscall_notes.process,
        &mut capture.syscall_stats.process,
    ] {
        for pid in col.iter_mut() {
            *pid = remap_proc(*pid)?;
        }
    }
    for row in dimensions {
        row.process = remap_proc(row.process)?;
    }
    Ok(())
}

/// With `lend`, the shared tables stay out of the capture; see [`decode_event_bundle_lent`].
fn decode_selected(
    sections: &[RawSection<'_>],
    shared: Option<&SharedSymbols<'_>>,
    cached_str_map: Option<&StringDecodeMap>,
    lend: bool,
    budget: &DecodeBudget,
    include: impl Fn(SectionKind) -> bool,
) -> Result<ChunkData, ObjectError> {
    let by_kind = index_sections(sections, shared, &include)?;
    let mut capture = Capture::default();
    let bundle_proc_remap = init_shared_or_strings(&by_kind, shared, lend, budget, &mut capture)?;

    // A lent pool passed `CheckedSymbols` once for every chunk.
    let borrowed = shared.filter(|_| lend);
    let pool: &[u8] = borrowed.map_or(&capture.strings, |sym| sym.strings);
    if borrowed.is_none() && !crate::image::valid_pool(pool, true) {
        return Err(ObjectError::Capture(
            "string pool is not NUL-terminated UTF-8".into(),
        ));
    }
    let owned_str_map;
    let str_map: &StringDecodeMap = if let Some(cached) = cached_str_map {
        cached
    } else {
        owned_str_map = StringDecodeMap::from_pool(pool)?;
        &owned_str_map
    };

    decode_process_and_module_tables(&by_kind, shared.is_some(), str_map, budget, &mut capture)?;
    decode_symbol_tables(&by_kind, str_map, budget, &mut capture)?;
    decode_sampling_and_zone_tables(
        &by_kind,
        include(SectionKind::Tasks),
        str_map,
        budget,
        &mut capture,
    )?;
    decode_telemetry_and_task_tables(&by_kind, str_map, budget, &mut capture)?;
    decode_syscall_tables(&by_kind, str_map, budget, &mut capture)?;

    let (chunks, mut dimensions, sanitizer_counts) = decode_metadata_sections(
        &by_kind,
        borrowed.map_or(&capture.strings, |sym| sym.strings),
        str_map,
        budget,
    )?;

    if let Some(proc_remap) = &bundle_proc_remap {
        remap_bundle_processes(proc_remap, &mut capture, &mut dimensions)?;
    }

    borrowed
        .map_or_else(
            || capture.validate(),
            |sym| capture.validate_references(sym),
        )
        .map_err(ObjectError::Capture)?;
    Ok(ChunkData {
        capture,
        chunks,
        dimensions,
        sanitizer_counts,
    })
}

type DecodedMetadata = (Vec<ChunkRow>, Vec<DimensionRow>, Vec<SanitizerCountRow>);

fn decode_metadata_sections(
    by_kind: &BTreeMap<SectionKind, RawSection<'_>>,
    pool: &[u8],
    str_map: &StringDecodeMap,
    budget: &DecodeBudget,
) -> Result<DecodedMetadata, ObjectError> {
    let mut chunks = Vec::new();
    let mut dimensions = Vec::new();
    let mut sanitizer_counts = Vec::new();

    let lookup_string = |id: u32| -> Result<String, ObjectError> {
        if id == NONE {
            return Ok(String::new());
        }
        if !crate::image::valid_reference(pool, id, true) {
            return Err(ObjectError::Capture(
                "string reference out of bounds".into(),
            ));
        }
        let text = Strings(pool).get(StrId(id));
        budget.take(text.len())?;
        Ok(text.to_owned())
    };

    if let Some(sec) = by_kind.get(&SectionKind::Chunk) {
        let r = open_table_section(sec.bytes, SectionKind::Chunk, budget)?;
        let n = r.rows as usize;
        charge_rows::<ChunkRow>(&r, n)?;
        let p = r.read_single_page()?;
        let agents = read_delta_u64_col(&p, WHOLE_SECTION_GROUP, 0, n)?;
        let numbers = read_delta_u64_col(&p, WHOLE_SECTION_GROUP, 1, n)?;
        let start_units = read_time_units_col(&p, r.base_time, WHOLE_SECTION_GROUP, 2, n)?;
        let ends = read_relative_time_col(&p, r.time_unit, WHOLE_SECTION_GROUP, 3, &start_units)?;
        let sampled = read_delta_u64_col(&p, WHOLE_SECTION_GROUP, 4, n)?;
        let presets = read_u8_col(&p, WHOLE_SECTION_GROUP, 5, n)?;
        let units = read_u8_col(&p, WHOLE_SECTION_GROUP, 6, n)?;
        let policies = read_delta_u64_col(&p, WHOLE_SECTION_GROUP, 7, n)?;
        let rules = read_string_col(&p, WHOLE_SECTION_GROUP, 8, n, str_map)?;
        for i in 0..n {
            let unit_byte = units.get(i).copied().unwrap_or(0);
            let time_unit =
                TimeUnit::from_number(unit_byte).ok_or_else(|| ObjectError::UnknownValue {
                    what: "chunk time_unit",
                    value: u64::from(unit_byte),
                })?;
            chunks.push(ChunkRow {
                agent: agents.get(i).copied().unwrap_or(0),
                number: numbers.get(i).copied().unwrap_or(0),
                start: r
                    .time_unit
                    .to_nanos(start_units.get(i).copied().unwrap_or(0)),
                end: ends.get(i).copied().unwrap_or(0),
                sampled_ns: sampled.get(i).copied().unwrap_or(0),
                preset: presets.get(i).copied().unwrap_or(0),
                time_unit,
                policy: policies.get(i).copied().unwrap_or(0),
                rules: lookup_string(rules.get(i).copied().unwrap_or(NONE))?,
            });
        }
    }

    if let Some(sec) = by_kind.get(&SectionKind::Dimensions) {
        let r = open_table_section(sec.bytes, SectionKind::Dimensions, budget)?;
        let n = r.rows as usize;
        charge_rows::<DimensionRow>(&r, n)?;
        let p = r.read_single_page()?;
        let procs = read_u32_col(&p, WHOLE_SECTION_GROUP, 0, n)?;
        let names = read_string_col(&p, WHOLE_SECTION_GROUP, 1, n, str_map)?;
        let vals = read_string_col(&p, WHOLE_SECTION_GROUP, 2, n, str_map)?;
        for i in 0..n {
            dimensions.push(DimensionRow {
                process: procs.get(i).copied().unwrap_or(NONE),
                name: lookup_string(names.get(i).copied().unwrap_or(NONE))?,
                value: lookup_string(vals.get(i).copied().unwrap_or(NONE))?,
            });
        }
    }

    if let Some(sec) = by_kind.get(&SectionKind::SanitizerCounts) {
        let r = open_table_section(sec.bytes, SectionKind::SanitizerCounts, budget)?;
        let n = r.rows as usize;
        charge_rows::<SanitizerCountRow>(&r, n)?;
        let p = r.read_single_page()?;
        let rules = read_string_col(&p, WHOLE_SECTION_GROUP, 0, n, str_map)?;
        let fields = read_delta_u64_col(&p, WHOLE_SECTION_GROUP, 1, n)?;
        let fired = read_delta_u64_col(&p, WHOLE_SECTION_GROUP, 2, n)?;
        for i in 0..n {
            let field = u16::try_from(fields.get(i).copied().unwrap_or(0))
                .map_err(|_| ObjectError::Layout("sanitizer field class exceeds u16".into()))?;
            sanitizer_counts.push(SanitizerCountRow {
                rule: lookup_string(rules.get(i).copied().unwrap_or(NONE))?,
                field,
                fired: fired.get(i).copied().unwrap_or(0),
            });
        }
    }

    Ok((chunks, dimensions, sanitizer_counts))
}

fn decode_thread_ranges(
    bytes: &[u8],
    kind: SectionKind,
    budget: &DecodeBudget,
) -> Result<ThreadRangesTable, ObjectError> {
    let r = open_table_section(bytes, kind, budget)?;
    let n = r.rows as usize;
    let p = r.read_single_page()?;
    let thread = read_u32_col(&p, WHOLE_SECTION_GROUP, 0, n)?;
    let count = read_u32_col(&p, WHOLE_SECTION_GROUP, 1, n)?;
    charge_rows::<u32>(&r, n)?;
    let start = prefix_sum_u32(&count);
    Ok(ThreadRangesTable {
        thread,
        start,
        count,
    })
}
