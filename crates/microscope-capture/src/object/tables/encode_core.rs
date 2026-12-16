//! Columnar `USCOPEOB v2` table encoders operating directly on native `SoA`
//! [`Capture`] columns.

use zerocopy::IntoBytes as _;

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

struct EncodeCtx<'a> {
    str_map: &'a StringEncodeMap,
    old_to_dfs: Option<&'a [u32]>,
    time_unit: TimeUnit,
    zstd_level: i32,
    key: u64,
}

impl EncodeCtx<'_> {
    fn base(&self, times: &[i64]) -> i64 {
        times.first().map_or(0, |&t| self.time_unit.to_units(t))
    }

    fn writer(&self, kind: SectionKind, rows: usize) -> Result<TableWriter, ObjectError> {
        TableWriter::new(kind, rows, TimeUnit::Ns, 0, self.zstd_level)
    }

    fn timed_writer(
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

    encode_settings(capture, &ctx, &mut sections)?;
    encode_modules(capture, &ctx, &mut sections)?;
    encode_processes(capture, &ctx, &mut sections)?;
    encode_threads(capture, &ctx, &mut sections)?;
    encode_mappings(capture, &ctx, &mut sections)?;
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
    encode_lines(capture, &ctx, &mut sections)?;
    encode_functions(capture, &ctx, &mut sections)?;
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
    encode_settings(capture, ctx, sections)?;
    encode_threads(capture, ctx, sections)?;
    encode_mappings(capture, ctx, sections)?;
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

fn encode_settings(
    capture: &Capture,
    ctx: &EncodeCtx<'_>,
    sections: &mut Vec<EncodedSection>,
) -> Result<(), ObjectError> {
    if capture.settings.is_empty() {
        return Ok(());
    }
    let mut w = ctx.writer(SectionKind::Settings, capture.settings.len())?;
    w.str_delta(0, &capture.settings.key, ctx.str_map)?;
    w.str_delta(1, &capture.settings.value, ctx.str_map)?;
    sections.push(w.finish(ctx.key)?);
    Ok(())
}

fn encode_modules(
    capture: &Capture,
    ctx: &EncodeCtx<'_>,
    sections: &mut Vec<EncodedSection>,
) -> Result<(), ObjectError> {
    if capture.modules.is_empty() {
        return Ok(());
    }
    let mut w = ctx.writer(SectionKind::Modules, capture.modules.len())?;
    w.str_delta(0, &capture.modules.path, ctx.str_map)?;
    w.str_delta(1, &capture.modules.build_id, ctx.str_map)?;
    w.bytes_col(2, capture.modules.digest.as_slice().as_bytes())?;
    w.u64_plain(3, &capture.modules.size)?;
    sections.push(w.finish(ctx.key)?);
    Ok(())
}

fn encode_processes(
    capture: &Capture,
    ctx: &EncodeCtx<'_>,
    sections: &mut Vec<EncodedSection>,
) -> Result<(), ObjectError> {
    if capture.processes.is_empty() {
        return Ok(());
    }
    let mut w = ctx.timed_writer(
        SectionKind::Processes,
        capture.processes.len(),
        &capture.processes.start,
    )?;
    w.u32_delta(0, &capture.processes.pid)?;
    w.str_delta(1, &capture.processes.name, ctx.str_map)?;
    let starts = w.time_delta(2, &capture.processes.start)?;
    w.time_rel(3, 2, &capture.processes.end, &starts)?;
    sections.push(w.finish(ctx.key)?);
    Ok(())
}

fn encode_threads(
    capture: &Capture,
    ctx: &EncodeCtx<'_>,
    sections: &mut Vec<EncodedSection>,
) -> Result<(), ObjectError> {
    if capture.threads.is_empty() {
        return Ok(());
    }
    let mut w = ctx.timed_writer(
        SectionKind::Threads,
        capture.threads.len(),
        &capture.threads.start,
    )?;
    w.u32_delta(0, &capture.threads.process)?;
    w.u32_delta(1, &capture.threads.tid)?;
    w.str_delta(2, &capture.threads.name, ctx.str_map)?;
    let starts = w.time_delta(3, &capture.threads.start)?;
    w.time_rel(4, 3, &capture.threads.end, &starts)?;
    sections.push(w.finish(ctx.key)?);
    Ok(())
}

fn encode_mappings(
    capture: &Capture,
    ctx: &EncodeCtx<'_>,
    sections: &mut Vec<EncodedSection>,
) -> Result<(), ObjectError> {
    if capture.mappings.is_empty() {
        return Ok(());
    }
    let mut w = ctx.timed_writer(
        SectionKind::Mappings,
        capture.mappings.len(),
        &capture.mappings.time,
    )?;
    w.u32_delta(0, &capture.mappings.process)?;
    w.u32_delta(1, &capture.mappings.module)?;
    w.u64_delta(2, &capture.mappings.start)?;
    w.u64_rel(3, 2, &capture.mappings.end, &capture.mappings.start)?;
    w.u64_plain(4, &capture.mappings.file_offset)?;
    w.u64_delta(5, &capture.mappings.bias)?;
    let _ = w.time_delta(6, &capture.mappings.time)?;
    sections.push(w.finish(ctx.key)?);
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

fn encode_lines(
    capture: &Capture,
    ctx: &EncodeCtx<'_>,
    sections: &mut Vec<EncodedSection>,
) -> Result<(), ObjectError> {
    if capture.lines.is_empty() {
        return Ok(());
    }
    let mut w = ctx.writer(SectionKind::Lines, capture.lines.len())?;
    w.u32_delta(0, &capture.lines.function)?;
    w.str_delta(1, &capture.lines.file, ctx.str_map)?;
    w.u32_delta(2, &capture.lines.number)?;
    w.u32_plain(3, &capture.lines.column)?;
    sections.push(w.finish(ctx.key)?);
    Ok(())
}

fn encode_functions(
    capture: &Capture,
    ctx: &EncodeCtx<'_>,
    sections: &mut Vec<EncodedSection>,
) -> Result<(), ObjectError> {
    if capture.functions.is_empty() {
        return Ok(());
    }
    let mut w = ctx.writer(SectionKind::Functions, capture.functions.len())?;
    w.str_delta(0, &capture.functions.name, ctx.str_map)?;
    w.u32_delta(1, &capture.functions.module)?;
    w.str_delta(2, &capture.functions.file, ctx.str_map)?;
    w.u32_plain(3, &capture.functions.line)?;
    w.u8_plain(4, &capture.functions.role)?;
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
    if include_sites && !capture.sites.is_empty() {
        let mut w = ctx.writer(SectionKind::Sites, capture.sites.len())?;
        w.str_delta(0, &capture.sites.name, ctx.str_map)?;
        w.str_delta(1, &capture.sites.file, ctx.str_map)?;
        w.u32_plain(2, &capture.sites.line)?;
        w.u32_delta(3, &capture.sites.module)?;
        w.u8_plain(4, &capture.sites.kind)?;
        sections.push(w.finish(ctx.key)?);
    }

    if !capture.zones.is_empty() {
        let mut w = ctx.timed_writer(
            SectionKind::Zones,
            capture.zones.len(),
            &capture.zones.start,
        )?;
        let starts = w.time_delta(0, &capture.zones.start)?;
        w.time_rel(1, 0, &capture.zones.end, &starts)?;
        w.u32_dict(2, &capture.zones.site)?;
        w.u32_plain(3, &capture.zones.flags)?;
        w.str_delta(4, &capture.zones.value, ctx.str_map)?;
        sections.push(w.finish(ctx.key)?);
    }

    if !capture.zone_ranges.is_empty() {
        let mut w = ctx.writer(SectionKind::ZoneRanges, capture.zone_ranges.len())?;
        w.u32_delta(0, &capture.zone_ranges.thread)?;
        w.u32_plain(1, &capture.zone_ranges.depth)?;
        w.u32_plain(2, &capture.zone_ranges.count)?;
        sections.push(w.finish(ctx.key)?);
    }

    if !capture.plots.is_empty() {
        let mut w =
            ctx.timed_writer(SectionKind::Plots, capture.plots.len(), &capture.plots.time)?;
        let _ = w.time_delta(0, &capture.plots.time)?;
        w.u64_delta(1, &capture.plots.value)?;
        w.u32_dict(2, &capture.plots.site)?;
        w.u32_delta(3, &capture.plots.thread)?;
        sections.push(w.finish(ctx.key)?);
    }

    if !capture.markers.is_empty() {
        let mut w = ctx.timed_writer(
            SectionKind::Markers,
            capture.markers.len(),
            &capture.markers.time,
        )?;
        let _ = w.time_delta(0, &capture.markers.time)?;
        w.u32_delta(1, &capture.markers.thread)?;
        w.u32_dict(2, &capture.markers.site)?;
        w.str_delta(3, &capture.markers.text, ctx.str_map)?;
        w.u8_plain(4, &capture.markers.kind)?;
        sections.push(w.finish(ctx.key)?);
    }

    if !capture.tasks.is_empty() {
        let mut w = ctx.timed_writer(
            SectionKind::Tasks,
            capture.tasks.len(),
            &capture.tasks.first_seen,
        )?;
        w.str_delta(0, &capture.tasks.runtime, ctx.str_map)?;
        w.u64_delta(1, &capture.tasks.number)?;
        w.u32_delta(2, &capture.tasks.root)?;
        w.str_delta(3, &capture.tasks.labels, ctx.str_map)?;
        let first = w.time_delta(4, &capture.tasks.first_seen)?;
        w.time_rel(5, 4, &capture.tasks.last_seen, &first)?;
        sections.push(w.finish(ctx.key)?);
    }

    if !capture.task_waits.is_empty() {
        let mut w = ctx.timed_writer(
            SectionKind::TaskWaits,
            capture.task_waits.len(),
            &capture.task_waits.time,
        )?;
        let _ = w.time_delta(0, &capture.task_waits.time)?;
        w.u64_plain(1, &capture.task_waits.weight)?;
        w.u32_delta(2, &capture.task_waits.task)?;
        w.stack_delta(3, &capture.task_waits.stack, ctx.old_to_dfs)?;
        w.str_delta(4, &capture.task_waits.state, ctx.str_map)?;
        sections.push(w.finish(ctx.key)?);
    }

    if !capture.gaps.is_empty() {
        let mut w = ctx.timed_writer(SectionKind::Gaps, capture.gaps.len(), &capture.gaps.start)?;
        let starts = w.time_delta(0, &capture.gaps.start)?;
        w.time_rel(1, 0, &capture.gaps.end, &starts)?;
        w.u8_plain(2, &capture.gaps.reason)?;
        sections.push(w.finish(ctx.key)?);
    }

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

    if !capture.syscall_notes.is_empty() {
        let mut w = ctx.timed_writer(
            SectionKind::SyscallNotes,
            capture.syscall_notes.len(),
            &capture.syscall_notes.time,
        )?;
        let _ = w.time_delta(0, &capture.syscall_notes.time)?;
        w.i64_zigzag_plain(1, &capture.syscall_notes.value)?;
        w.u64_plain(2, &capture.syscall_notes.extra)?;
        w.u32_delta(3, &capture.syscall_notes.thread)?;
        w.u32_delta(4, &capture.syscall_notes.process)?;
        w.str_delta(5, &capture.syscall_notes.text, ctx.str_map)?;
        w.stack_delta(6, &capture.syscall_notes.stack, ctx.old_to_dfs)?;
        w.u32_plain(7, &capture.syscall_notes.blob_len)?;
        w.u32_delta(8, &capture.syscall_notes.calls)?;
        w.u8_plain(9, &capture.syscall_notes.kind)?;
        w.u8_plain(10, &capture.syscall_notes.flags)?;
        sections.push(w.finish(ctx.key)?);
    }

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

fn encode_off_cpu(
    capture: &Capture,
    time_unit: TimeUnit,
    zstd_level: i32,
    key: u64,
) -> Result<EncodedSection, ObjectError> {
    let total = capture.off_cpu.len();
    let base = capture
        .off_cpu
        .time
        .first()
        .map_or(0, |&t| time_unit.to_units(t));
    let mut resets = EncodeResetCursor::new(&capture.off_cpu_ranges, total);
    let use_thread_reset = resets.is_some();

    let mut w = SectionWriter::new(
        SectionKind::OffCpu,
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
        let slice = capture.off_cpu.slice(start..end);
        let mut min_t = i64::MAX;
        let mut max_t = i64::MIN;
        let mut gaps = Vec::with_capacity(len);
        let mut durations = Vec::with_capacity(len);
        let mut packed = Vec::with_capacity(len);

        let mut prev_end = base;
        for (local_idx, row) in slice.iter().enumerate() {
            let global_idx = start + local_idx;
            let end_ns = row.time.saturating_add_unsigned(row.duration);
            let s = time_unit.to_units(row.time);
            let e = time_unit.to_units(end_ns).max(s);
            min_t = min_t.min(time_unit.to_nanos(s));
            max_t = max_t.max(time_unit.to_nanos(e));
            let dur = e.abs_diff(s);
            let range_reset = resets
                .as_mut()
                .is_some_and(|cursor| cursor.is_reset(global_idx));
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

        if time_unit == TimeUnit::Ns {
            w.add_binned_2b(WHOLE_SECTION_GROUP, 0, &gaps)?;
            w.add_binned_2b(WHOLE_SECTION_GROUP, 1, &durations)?;
        } else {
            add_u64_col(
                &mut w,
                WHOLE_SECTION_GROUP,
                0,
                Coding::VarintPlain,
                NO_KEY_COLUMN,
                &gaps,
            )?;
            add_plain_u64_col(&mut w, WHOLE_SECTION_GROUP, 1, &durations)?;
        }
        add_plain_u64_col(&mut w, WHOLE_SECTION_GROUP, 2, &packed)?;
        if use_thread_reset {
            w.add_constant(WHOLE_SECTION_GROUP, 3, 1)?;
        }

        w.finish_page(min_t, max_t, count_u32(len)?)?;
        start = end;
    }

    w.finish_paged(key)
}
