//! Columnar `USCOPEOB v2` table encoders operating directly on native `SoA`
//! [`Capture`] columns.

use super::super::codec::{
    Coding, NO_KEY_COLUMN, SectionWriter, WHOLE_SECTION_GROUP, delta_encode_i64, encode_bp_tree,
    forest_to_dfs, relative_encode_i64, zigzag_encode,
};
use super::super::{DEFAULT_PAGE_ROWS, EncodedSection, ObjectError, SectionKind, TimeUnit};
use super::encode_syscalls::{
    encode_syscall_blobs, encode_syscall_stats_and_errnos, encode_syscalls,
};
use super::{
    ChunkData, StringEncodeMap, TABLE_VERSION, TableWriter, add_delta_u64_col, add_plain_u64_col,
    add_u64_col, count_u32, intern_extra_strings, remap_stack,
};
use crate::capture::Capture;
use crate::capture::records::{FrameKind, ThreadRangesTable};

#[derive(Debug)]
pub struct SharedStringIndex<'a> {
    text_to_id: foldhash::HashMap<&'a str, u32>,
}

impl<'a> SharedStringIndex<'a> {
    pub fn build(shared_strings: &'a [u8]) -> Result<Self, ObjectError> {
        let mut text_to_id = foldhash::HashMap::default();
        let mut id = 0_u32;
        let mut at = 0_usize;
        while at < shared_strings.len() {
            let rel = memchr::memchr(0, &shared_strings[at..]).ok_or_else(|| {
                ObjectError::Capture("shared string pool not NUL-terminated".into())
            })?;
            let text = std::str::from_utf8(&shared_strings[at..at + rel])
                .map_err(|_| ObjectError::Capture("shared string pool invalid UTF-8".into()))?;
            text_to_id.entry(text).or_insert(id);
            id = id
                .checked_add(1)
                .ok_or(ObjectError::Limit("string count exceeds u32"))?;
            at += rel + 1;
        }
        Ok(Self { text_to_id })
    }
}

pub(super) struct EncodeCtx<'a> {
    pub(super) str_map: &'a StringEncodeMap,
    pub(super) old_to_dfs: Option<&'a [u32]>,
    pub(super) time_unit: TimeUnit,
    pub(super) zstd_level: i32,
    pub(super) key: u64,
}

impl EncodeCtx<'_> {
    fn base(&self, times: &[i64]) -> i64 {
        times.first().map_or(0, |&t| self.time_unit.to_units(t))
    }

    pub(super) fn writer(
        &self,
        kind: SectionKind,
        rows: usize,
    ) -> Result<TableWriter, ObjectError> {
        TableWriter::new(kind, rows, TimeUnit::Ns, 0, self.zstd_level)
    }

    pub(super) fn timed_writer(
        &self,
        kind: SectionKind,
        rows: usize,
        times: &[i64],
    ) -> Result<TableWriter, ObjectError> {
        TableWriter::new(
            kind,
            rows,
            self.time_unit,
            self.base(times),
            self.zstd_level,
        )
    }
}

pub fn encode_event_bundle(
    data: &ChunkData,
    shared_strings: &[u8],
    shared_process_ids: &[u32],
    time_unit: TimeUnit,
    zstd_level: i32,
    key: u64,
) -> Result<Vec<EncodedSection>, ObjectError> {
    let shared_index = SharedStringIndex::build(shared_strings)?;
    encode_event_bundle_with_index(
        data,
        &shared_index,
        shared_process_ids,
        time_unit,
        zstd_level,
        key,
    )
}

/// Encodes per-machine event tables referencing a shared Tier A string/symbol
/// pool (`SharedStringIndex`) instead of embedding duplicate strings and symbols.
pub fn encode_event_bundle_with_index(
    data: &ChunkData,
    shared_index: &SharedStringIndex<'_>,
    shared_process_ids: &[u32],
    time_unit: TimeUnit,
    zstd_level: i32,
    key: u64,
) -> Result<Vec<EncodedSection>, ObjectError> {
    let shared_text_to_id = &shared_index.text_to_id;

    let mut local_to_shared_id = foldhash::HashMap::default();
    let mut at = 0_usize;
    while at < data.capture.strings.len() {
        let off =
            u32::try_from(at).map_err(|_| ObjectError::Limit("string pool offset exceeds u32"))?;
        let rel = memchr::memchr(0, &data.capture.strings[at..])
            .ok_or_else(|| ObjectError::Capture("capture string pool not NUL-terminated".into()))?;
        let text = std::str::from_utf8(&data.capture.strings[at..at + rel])
            .map_err(|_| ObjectError::Capture("capture string pool invalid UTF-8".into()))?;
        let &shared_id = shared_text_to_id.get(text).ok_or_else(|| {
            ObjectError::Capture(format!("string {text:?} missing from shared Tier A pool"))
        })?;
        local_to_shared_id.insert(off, shared_id);
        at += rel + 1;
    }

    let str_map =
        StringEncodeMap::from_raw_map(local_to_shared_id, count_u32(shared_text_to_id.len())?);
    let ctx = EncodeCtx {
        str_map: &str_map,
        old_to_dfs: None,
        time_unit,
        zstd_level,
        key,
    };

    let capture = &data.capture;
    let mut sections = Vec::new();

    {
        let mut w = ctx.writer(SectionKind::Processes, shared_process_ids.len())?;
        w.u32_delta(0, shared_process_ids)?;
        sections.push(w.finish(key)?);
    }

    encode_per_chunk_core_tables(capture, &ctx, true, &mut sections)?;
    encode_event_tables(capture, &ctx, false, &mut sections)?;

    let lookup_text = |text: &str| -> Result<u64, ObjectError> {
        if text.is_empty() {
            return Ok(0);
        }
        let &id = shared_text_to_id.get(text).ok_or_else(|| {
            ObjectError::Capture(format!("metadata string {text:?} missing from shared pool"))
        })?;
        Ok(u64::from(id) + 1)
    };
    let chunk_rules = data
        .chunks
        .iter()
        .map(|c| lookup_text(&c.rules))
        .collect::<Result<Vec<_>, _>>()?;
    let dim_names = data
        .dimensions
        .iter()
        .map(|d| lookup_text(&d.name))
        .collect::<Result<Vec<_>, _>>()?;
    let dim_vals = data
        .dimensions
        .iter()
        .map(|d| lookup_text(&d.value))
        .collect::<Result<Vec<_>, _>>()?;
    let count_rules = data
        .sanitizer_counts
        .iter()
        .map(|s| lookup_text(&s.rule))
        .collect::<Result<Vec<_>, _>>()?;
    encode_metadata_tables(
        data,
        &chunk_rules,
        (&dim_names, &dim_vals),
        &count_rules,
        &ctx,
        &mut sections,
    )?;

    Ok(sections)
}

pub fn encode_tables(
    data: &ChunkData,
    time_unit: TimeUnit,
    zstd_level: i32,
    key: u64,
) -> Result<Vec<EncodedSection>, ObjectError> {
    let capture = &data.capture;
    let mut sections = Vec::new();
    let (all_strings, chunk_rule_refs, dim_string_refs, count_rule_refs) =
        intern_extra_strings(data);
    let str_map = StringEncodeMap::from_pool(&all_strings)?;

    let (dfs_parents, old_to_dfs, dfs_to_old) = forest_to_dfs(&capture.stacks.parent);
    let ctx = EncodeCtx {
        str_map: &str_map,
        old_to_dfs: Some(&old_to_dfs),
        time_unit,
        zstd_level,
        key,
    };

    if !all_strings.is_empty() {
        let mut w = TableWriter::new(
            SectionKind::Strings,
            str_map.count() as usize,
            TimeUnit::Ns,
            0,
            zstd_level,
        )?;
        w.bytes_col(0, &all_strings)?;
        sections.push(w.finish(key)?);
    }

    super::settings_codec::encode(capture, &ctx, &mut sections)?;
    super::modules_codec::encode(capture, &ctx, &mut sections)?;
    super::processes_codec::encode(capture, &ctx, &mut sections)?;
    super::threads_codec::encode(capture, &ctx, &mut sections)?;
    super::mappings_codec::encode(capture, &ctx, &mut sections)?;
    encode_frames(capture, &ctx, &mut sections)?;
    encode_stacks(capture, &dfs_parents, &dfs_to_old, &ctx, &mut sections)?;

    if !capture.samples.is_empty() {
        sections.push(encode_samples(
            capture,
            ctx.old_to_dfs,
            time_unit,
            zstd_level,
            key,
        )?);
    }
    if !capture.sample_ranges.is_empty() {
        sections.push(encode_thread_ranges(
            SectionKind::SampleRanges,
            &capture.sample_ranges,
            zstd_level,
            key,
        )?);
    }

    encode_frame_symbols(capture, &ctx, &mut sections)?;
    super::lines_codec::encode(capture, &ctx, &mut sections)?;
    super::functions_codec::encode(capture, &ctx, &mut sections)?;
    encode_accounting(capture, &ctx, false, &mut sections)?;

    if !capture.off_cpu.is_empty() {
        sections.push(encode_off_cpu(capture, time_unit, zstd_level, key)?);
    }
    if !capture.off_cpu_ranges.is_empty() {
        sections.push(encode_thread_ranges(
            SectionKind::OffCpuRanges,
            &capture.off_cpu_ranges,
            zstd_level,
            key,
        )?);
    }

    encode_event_tables(capture, &ctx, true, &mut sections)?;

    let chunk_rules = str_map.encode_refs(chunk_rule_refs)?;
    let dim_names = str_map.encode_refs(dim_string_refs.iter().map(|&(n, _)| n))?;
    let dim_vals = str_map.encode_refs(dim_string_refs.iter().map(|&(_, v)| v))?;
    let count_rules = str_map.encode_refs(count_rule_refs)?;
    encode_metadata_tables(
        data,
        &chunk_rules,
        (&dim_names, &dim_vals),
        &count_rules,
        &ctx,
        &mut sections,
    )?;

    Ok(sections)
}

fn encode_per_chunk_core_tables(
    capture: &Capture,
    ctx: &EncodeCtx<'_>,
    accounting_delta_kinds: bool,
    sections: &mut Vec<EncodedSection>,
) -> Result<(), ObjectError> {
    super::settings_codec::encode(capture, ctx, sections)?;
    super::threads_codec::encode(capture, ctx, sections)?;
    super::mappings_codec::encode(capture, ctx, sections)?;
    if !capture.samples.is_empty() {
        sections.push(encode_samples(
            capture,
            ctx.old_to_dfs,
            ctx.time_unit,
            ctx.zstd_level,
            ctx.key,
        )?);
    }
    if !capture.sample_ranges.is_empty() {
        sections.push(encode_thread_ranges(
            SectionKind::SampleRanges,
            &capture.sample_ranges,
            ctx.zstd_level,
            ctx.key,
        )?);
    }
    encode_accounting(capture, ctx, accounting_delta_kinds, sections)?;
    if !capture.off_cpu.is_empty() {
        sections.push(encode_off_cpu(
            capture,
            ctx.time_unit,
            ctx.zstd_level,
            ctx.key,
        )?);
    }
    if !capture.off_cpu_ranges.is_empty() {
        sections.push(encode_thread_ranges(
            SectionKind::OffCpuRanges,
            &capture.off_cpu_ranges,
            ctx.zstd_level,
            ctx.key,
        )?);
    }
    Ok(())
}

fn encode_frames(
    capture: &Capture,
    ctx: &EncodeCtx<'_>,
    sections: &mut Vec<EncodedSection>,
) -> Result<(), ObjectError> {
    if capture.frames.is_empty() {
        return Ok(());
    }
    let mut w = ctx.writer(SectionKind::Frames, capture.frames.len())?;
    let mut addrs = Vec::with_capacity(capture.frames.len());
    for (&addr, &kind) in capture.frames.address.iter().zip(&capture.frames.kind) {
        if FrameKind::from_number(kind).is_some_and(FrameKind::named) {
            let off = u32::try_from(addr)
                .map_err(|_| ObjectError::Capture("named frame key exceeds u32".into()))?;
            addrs.push(ctx.str_map.encode_ref(off)?);
        } else {
            addrs.push(addr);
        }
    }
    w.u64_delta(0, &addrs)?;
    w.u32_delta(1, &capture.frames.module)?;
    w.u8_plain(2, &capture.frames.kind)?;
    w.u8_plain(3, &capture.frames.role)?;
    sections.push(w.finish(ctx.key)?);
    Ok(())
}

fn encode_stacks(
    capture: &Capture,
    dfs_parents: &[u32],
    dfs_to_old: &[usize],
    ctx: &EncodeCtx<'_>,
    sections: &mut Vec<EncodedSection>,
) -> Result<(), ObjectError> {
    if capture.stacks.is_empty() {
        return Ok(());
    }
    let mut w = SectionWriter::new(
        SectionKind::Stacks,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(dfs_parents.len())?,
        0,
        ctx.zstd_level,
    );
    let bp = encode_bp_tree(dfs_parents);
    let frames: Vec<u64> = dfs_to_old
        .iter()
        .map(|&old| u64::from(capture.stacks.frame.get(old).copied().unwrap_or(0)))
        .collect();
    w.add_column(WHOLE_SECTION_GROUP, 0, Coding::BpTree, NO_KEY_COLUMN, &bp)?;
    add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 1, &frames)?;
    sections.push(w.finish(ctx.key)?);
    Ok(())
}

fn encode_frame_symbols(
    capture: &Capture,
    ctx: &EncodeCtx<'_>,
    sections: &mut Vec<EncodedSection>,
) -> Result<(), ObjectError> {
    if capture.frame_symbols.is_empty() {
        return Ok(());
    }
    let mut w = ctx.writer(SectionKind::FrameSymbols, capture.frame_symbols.len())?;
    let mut running = 0_u32;
    let tiles = capture
        .frame_symbols
        .start
        .iter()
        .zip(&capture.frame_symbols.count)
        .all(|(&start, &count)| {
            let ok = start == running;
            running = running.saturating_add(count);
            ok
        });
    w.u32_plain(0, &capture.frame_symbols.count)?;
    if !tiles {
        w.u32_delta(1, &capture.frame_symbols.start)?;
    }
    sections.push(w.finish(ctx.key)?);
    Ok(())
}

fn encode_accounting(
    capture: &Capture,
    ctx: &EncodeCtx<'_>,
    delta_kinds: bool,
    sections: &mut Vec<EncodedSection>,
) -> Result<(), ObjectError> {
    if capture.accounting.is_empty() {
        return Ok(());
    }
    let mut w = ctx.writer(SectionKind::Accounting, capture.accounting.len())?;
    if delta_kinds {
        w.u32_delta(0, &capture.accounting.kind)?;
    } else {
        w.u32_plain(0, &capture.accounting.kind)?;
    }
    w.u64_plain(1, &capture.accounting.value)?;
    sections.push(w.finish(ctx.key)?);
    Ok(())
}

fn encode_event_tables(
    capture: &Capture,
    ctx: &EncodeCtx<'_>,
    include_sites: bool,
    sections: &mut Vec<EncodedSection>,
) -> Result<(), ObjectError> {
    if include_sites {
        super::sites_codec::encode(capture, ctx, sections)?;
    }
    encode_zones(capture, ctx, sections)?;
    super::zone_ranges_codec::encode(capture, ctx, sections)?;
    super::plots_codec::encode(capture, ctx, sections)?;
    super::markers_codec::encode(capture, ctx, sections)?;
    super::tasks_codec::encode(capture, ctx, sections)?;
    super::task_waits_codec::encode(capture, ctx, sections)?;
    super::gaps_codec::encode(capture, ctx, sections)?;
    encode_syscall_event_tables(capture, ctx, sections)
}

fn encode_syscall_event_tables(
    capture: &Capture,
    ctx: &EncodeCtx<'_>,
    sections: &mut Vec<EncodedSection>,
) -> Result<(), ObjectError> {
    if !capture.syscalls.is_empty() {
        sections.push(encode_syscalls(
            capture,
            ctx.old_to_dfs,
            ctx.time_unit,
            ctx.zstd_level,
            ctx.key,
        )?);
    }

    if !capture.syscall_blobs.is_empty() {
        sections.push(encode_syscall_blobs(capture, ctx.zstd_level, ctx.key)?);
    }

    super::syscall_notes_codec::encode(capture, ctx, sections)?;

    if !capture.syscall_stats.is_empty() || !capture.syscall_errnos.is_empty() {
        let (stats_sec, errnos_sec) =
            encode_syscall_stats_and_errnos(capture, ctx.zstd_level, ctx.key)?;
        if let Some(sec) = stats_sec {
            sections.push(sec);
        }
        if let Some(sec) = errnos_sec {
            sections.push(sec);
        }
    }

    Ok(())
}

fn encode_metadata_tables(
    data: &ChunkData,
    chunk_rules: &[u64],
    (dim_names, dim_vals): (&[u64], &[u64]),
    count_rules: &[u64],
    ctx: &EncodeCtx<'_>,
    sections: &mut Vec<EncodedSection>,
) -> Result<(), ObjectError> {
    if !data.chunks.is_empty() {
        let base = data.chunks.first().map_or(0, |c| c.start);
        let mut w = SectionWriter::new(
            SectionKind::Chunk,
            TABLE_VERSION,
            TimeUnit::Ns,
            count_u32(data.chunks.len())?,
            base,
            ctx.zstd_level,
        );
        let agents: Vec<u64> = data.chunks.iter().map(|c| c.agent).collect();
        let numbers: Vec<u64> = data.chunks.iter().map(|c| c.number).collect();
        let starts: Vec<i64> = data.chunks.iter().map(|c| c.start).collect();
        let ends: Vec<i64> = data.chunks.iter().map(|c| c.end).collect();
        let sampled: Vec<u64> = data.chunks.iter().map(|c| c.sampled_ns).collect();
        let presets: Vec<u64> = data.chunks.iter().map(|c| u64::from(c.preset)).collect();
        let units: Vec<u64> = data
            .chunks
            .iter()
            .map(|c| u64::from(c.time_unit as u8))
            .collect();
        let policies: Vec<u64> = data.chunks.iter().map(|c| c.policy).collect();
        add_plain_u64_col(&mut w, WHOLE_SECTION_GROUP, 0, &agents)?;
        add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 1, &numbers)?;
        add_u64_col(
            &mut w,
            WHOLE_SECTION_GROUP,
            2,
            Coding::VarintDelta,
            NO_KEY_COLUMN,
            &delta_encode_i64(&starts, base),
        )?;
        add_u64_col(
            &mut w,
            WHOLE_SECTION_GROUP,
            3,
            Coding::VarintRelative,
            2,
            &relative_encode_i64(&ends, &starts),
        )?;
        add_plain_u64_col(&mut w, WHOLE_SECTION_GROUP, 4, &sampled)?;
        add_plain_u64_col(&mut w, WHOLE_SECTION_GROUP, 5, &presets)?;
        add_plain_u64_col(&mut w, WHOLE_SECTION_GROUP, 6, &units)?;
        add_plain_u64_col(&mut w, WHOLE_SECTION_GROUP, 7, &policies)?;
        add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 8, chunk_rules)?;
        sections.push(w.finish(ctx.key)?);
    }

    if !data.dimensions.is_empty() {
        let mut w = SectionWriter::new(
            SectionKind::Dimensions,
            TABLE_VERSION,
            TimeUnit::Ns,
            count_u32(data.dimensions.len())?,
            0,
            ctx.zstd_level,
        );
        let procs: Vec<u64> = data
            .dimensions
            .iter()
            .map(|d| u64::from(d.process))
            .collect();
        add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 0, &procs)?;
        add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 1, dim_names)?;
        add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 2, dim_vals)?;
        sections.push(w.finish(ctx.key)?);
    }

    if !data.sanitizer_counts.is_empty() {
        let mut w = SectionWriter::new(
            SectionKind::SanitizerCounts,
            TABLE_VERSION,
            TimeUnit::Ns,
            count_u32(data.sanitizer_counts.len())?,
            0,
            ctx.zstd_level,
        );
        let fields: Vec<u64> = data
            .sanitizer_counts
            .iter()
            .map(|s| u64::from(s.field))
            .collect();
        let fired: Vec<u64> = data.sanitizer_counts.iter().map(|s| s.fired).collect();
        add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 0, count_rules)?;
        add_plain_u64_col(&mut w, WHOLE_SECTION_GROUP, 1, &fields)?;
        add_plain_u64_col(&mut w, WHOLE_SECTION_GROUP, 2, &fired)?;
        sections.push(w.finish(ctx.key)?);
    }

    Ok(())
}

fn encode_thread_ranges(
    kind: SectionKind,
    ranges: &ThreadRangesTable,
    zstd_level: i32,
    key: u64,
) -> Result<EncodedSection, ObjectError> {
    let mut w = TableWriter::new(kind, ranges.len(), TimeUnit::Ns, 0, zstd_level)?;
    w.u32_delta(0, &ranges.thread)?;
    w.u32_plain(1, &ranges.count)?;
    w.finish(key)
}

struct EncodeResetCursor<'a> {
    starts: &'a [u32],
    counts: &'a [u32],
    idx: usize,
    next_reset: usize,
}

impl<'a> EncodeResetCursor<'a> {
    fn new(ranges: &'a ThreadRangesTable, total_rows: usize) -> Option<Self> {
        if ranges.is_empty() {
            return None;
        }
        let mut running = 0_usize;
        for (&start, &count) in ranges.start.iter().zip(&ranges.count) {
            let start = start as usize;
            let count = count as usize;
            if start != running || start.saturating_add(count) > total_rows {
                return None;
            }
            running += count;
        }
        if running != total_rows {
            return None;
        }
        let mut cursor = Self {
            starts: &ranges.start,
            counts: &ranges.count,
            idx: 0,
            next_reset: usize::MAX,
        };
        cursor.advance_next();
        Some(cursor)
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

    #[inline]
    fn is_reset(&mut self, row: usize) -> bool {
        if row == self.next_reset {
            self.advance_next();
            true
        } else {
            false
        }
    }
}

fn encode_samples(
    capture: &Capture,
    old_to_dfs: Option<&[u32]>,
    time_unit: TimeUnit,
    zstd_level: i32,
    key: u64,
) -> Result<EncodedSection, ObjectError> {
    let total = capture.samples.len();
    let base = capture
        .samples
        .time
        .first()
        .map_or(0, |&t| time_unit.to_units(t));
    let mut resets = EncodeResetCursor::new(&capture.sample_ranges, total);
    let use_thread_reset = resets.is_some();

    let mut w = SectionWriter::new(
        SectionKind::Samples,
        TABLE_VERSION,
        time_unit,
        count_u32(total)?,
        base,
        zstd_level,
    );

    let mut start = 0_usize;
    while start < total {
        let end = (start + DEFAULT_PAGE_ROWS).min(total);
        let len = end - start;
        let times = &capture.samples.time[start..end];
        let weights = &capture.samples.weight[start..end];
        let raw_stacks = &capture.samples.stack[start..end];
        let raw_tasks = &capture.samples.task[start..end];

        let mut min_t = i64::MAX;
        let mut max_t = i64::MIN;
        let mut time_deltas = Vec::with_capacity(len);
        let mut prev = base;
        for (local_idx, &raw_t) in times.iter().enumerate() {
            let global_idx = start + local_idx;
            let t = time_unit.to_units(raw_t);
            let decoded_t = time_unit.to_nanos(t);
            min_t = min_t.min(decoded_t);
            max_t = max_t.max(decoded_t);
            let range_reset = resets
                .as_mut()
                .is_some_and(|cursor| cursor.is_reset(global_idx));
            let anchor = if local_idx == 0 || range_reset {
                base
            } else {
                prev
            };
            time_deltas.push(zigzag_encode(t.wrapping_sub(anchor)));
            prev = t;
        }

        let stacks: Vec<u64> = raw_stacks
            .iter()
            .map(|&s| u64::from(remap_stack(s, old_to_dfs)))
            .collect();
        let tasks: Vec<u64> = raw_tasks.iter().map(|&t| u64::from(t)).collect();

        let reset_key = if use_thread_reset { 1 } else { NO_KEY_COLUMN };
        if time_unit == TimeUnit::Ns {
            w.add_binned_2b(WHOLE_SECTION_GROUP, 0, &time_deltas)?;
        } else {
            add_u64_col(
                &mut w,
                WHOLE_SECTION_GROUP,
                0,
                Coding::VarintPlain,
                reset_key,
                &time_deltas,
            )?;
        }
        if use_thread_reset {
            w.add_constant(WHOLE_SECTION_GROUP, 4, 1)?;
        }
        add_plain_u64_col(&mut w, WHOLE_SECTION_GROUP, 1, weights)?;
        add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 2, &stacks)?;
        add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 3, &tasks)?;
        if !capture.sample_events.is_empty() {
            let events: Vec<u64> = (start..end)
                .map(|idx| u64::from(capture.sample_events.get(idx).copied().unwrap_or(0)))
                .collect();
            add_delta_u64_col(&mut w, WHOLE_SECTION_GROUP, 5, &events)?;
        }

        w.finish_page(min_t, max_t, count_u32(len)?)?;
        start = end;
    }

    w.finish_paged(key)
}

fn encode_zones(
    capture: &Capture,
    ctx: &EncodeCtx<'_>,
    sections: &mut Vec<EncodedSection>,
) -> Result<(), ObjectError> {
    if ctx.time_unit == TimeUnit::Ns {
        return super::zones_codec::encode(capture, ctx, sections);
    }
    let table = &capture.zones;
    if table.is_empty() {
        return Ok(());
    }
    let mut starts = table.start.clone();
    let mut ends = table.end.clone();
    super::round_zone_ranges_preserving_duration(
        &mut starts,
        &mut ends,
        &capture.zone_ranges,
        ctx.time_unit,
    );
    let base = starts.first().copied().unwrap_or(0);
    let mut w = TableWriter::new(
        SectionKind::Zones,
        table.len(),
        TimeUnit::Ns,
        base,
        ctx.zstd_level,
    )?;
    let anchor = w.time_delta(0, &starts)?;
    w.time_rel(1, 0, &ends, &anchor)?;
    w.u32_dict(2, &table.site)?;
    w.u32_plain(3, &table.flags)?;
    w.str_delta(4, &table.value, ctx.str_map)?;
    sections.push(w.finish(ctx.key)?);
    Ok(())
}

fn encode_off_cpu(
    capture: &Capture,
    time_unit: TimeUnit,
    zstd_level: i32,
    key: u64,
) -> Result<EncodedSection, ObjectError> {
    let total = capture.off_cpu.len();
    let quantize = |t: i64| {
        if t == crate::capture::records::UNSEEN || time_unit == TimeUnit::Ns {
            t
        } else {
            time_unit.round_down(t)
        }
    };
    let base = capture.off_cpu.time.first().map_or(0, |&t| quantize(t));
    let mut resets = EncodeResetCursor::new(&capture.off_cpu_ranges, total);
    let use_thread_reset = resets.is_some();

    // Always encode off-CPU section timestamps in nanoseconds so start timestamps can be
    // quantized to `time_unit` while preserving exact nanosecond durations.
    let mut w = SectionWriter::new(
        SectionKind::OffCpu,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(total)?,
        base,
        zstd_level,
    );

    let mut start = 0_usize;
    let mut range_prev_end: Option<i64> = None;
    while start < total {
        let end = (start + DEFAULT_PAGE_ROWS).min(total);
        let len = end - start;
        let slice = capture.off_cpu.slice(start..end);
        let mut min_t = i64::MAX;
        let mut max_t = i64::MIN;
        let mut gaps = Vec::with_capacity(len);
        let mut durations = Vec::with_capacity(len);
        let mut packed = Vec::with_capacity(len);

        let mut prev_end = base;
        for (local_idx, row) in slice.iter().enumerate() {
            let global_idx = start + local_idx;
            let range_reset = resets
                .as_mut()
                .is_some_and(|cursor| cursor.is_reset(global_idx));
            if range_reset {
                range_prev_end = None;
            }
            let mut s = quantize(row.time);
            if time_unit != TimeUnit::Ns
                && s != crate::capture::records::UNSEEN
                && let Some(pe) = range_prev_end
            {
                s = s.max(pe);
            }
            let dur = row.duration;
            let e = s.saturating_add_unsigned(dur);
            if s != crate::capture::records::UNSEEN {
                range_prev_end = Some(e);
            }
            min_t = min_t.min(s);
            max_t = max_t.max(e);
            let anchor = if local_idx == 0 || range_reset {
                base
            } else {
                prev_end
            };
            gaps.push(zigzag_encode(s.wrapping_sub(anchor)));
            durations.push(dur);
            packed.push(u64::from((row.flags << 1) | (row.preempted & 1)));
            prev_end = e;
        }

        w.add_binned_2b(WHOLE_SECTION_GROUP, 0, &gaps)?;
        w.add_binned_2b(WHOLE_SECTION_GROUP, 1, &durations)?;
        add_plain_u64_col(&mut w, WHOLE_SECTION_GROUP, 2, &packed)?;
        if use_thread_reset {
            w.add_constant(WHOLE_SECTION_GROUP, 3, 1)?;
        }

        w.finish_page(min_t, max_t, count_u32(len)?)?;
        start = end;
    }

    w.finish_paged(key)
}
