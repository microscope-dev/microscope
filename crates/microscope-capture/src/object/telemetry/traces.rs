use std::collections::BTreeMap;

use super::{
    SpanEventRecord, SpanLinkRecord, SpanRecord, StringTable, StringTableBuilder, TracesChunk,
    count_u32, decode_i64_deltas, decode_meta_section, encode_i64_deltas, encode_meta_section,
    find_section, open_section,
};
use crate::object::codec::{
    Coding, DecodeBudget, NO_KEY_COLUMN, SectionWriter, WHOLE_SECTION_GROUP,
};
use crate::object::columnar::define_columnar_codec;
use crate::object::tables::TABLE_VERSION;
use crate::object::{
    EncodedSection, MAX_DECOMPRESSED_OBJECT_BYTES, ObjectError, RawSection, SectionKind, TimeUnit,
};

// Traces columnar codec (sections 50..=55)
// ---------------------------------------------------------------------------

define_columnar_codec! {
    telemetry encode_spans_table / decode_spans_table {
        section: SectionKind::Spans,
        time_unit: TimeUnit::Ns,
        record: SpanRecord,
        base_ts: ts_ns,
        columns: [
            0 => ts_ns: i64_delta,
            1 => duration_ns: u64,
            2 => trace_id: fixed_16,
            3 => span_id: u64,
            4 => parent_span_id: u64,
            5 => pid: u32,
            6 => tid: u32,
            7 => name: str,
            8 => kind: u8,
            9 => status: u8,
            10 => status_message: str,
            11 => service: str,
            12 => env: str,
            13 => version: str,
            14 => process: str,
            15 => container: str,
            16 => namespace: str,
            17 => scope: str,
        ],
        defaults: [
            resource: BTreeMap::new(),
            attrs: BTreeMap::new(),
            events: Vec::new(),
            links: Vec::new(),
        ]
    }
}

fn encode_span_aux_tables<'a>(
    spans: &'a [SpanRecord],
    strs: &mut StringTableBuilder<'a>,
    key: u64,
    zstd_level: i32,
) -> Result<[EncodedSection; 3], ObjectError> {
    // SpanAttrs scope: 0 = span attrs, 1 = span resource, 2 = event attrs, 3 = link attrs
    let (mut attr_owner, mut attr_scope, mut attr_keys, mut attr_vals) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut ev_span_idx, mut ev_ts, mut ev_names) = (Vec::new(), Vec::new(), Vec::new());
    let (mut link_parent_idx, mut link_trace_ids, mut link_target_span) =
        (Vec::new(), Vec::new(), Vec::new());

    let mut push_attrs = |owner: u64,
                          scope: u8,
                          map: &'a BTreeMap<String, String>,
                          strs: &mut StringTableBuilder<'a>| {
        for (k, v) in map {
            attr_owner.push(owner);
            attr_scope.push(scope);
            attr_keys.push(strs.intern(k));
            attr_vals.push(strs.intern(v));
        }
    };

    for (idx, sp) in spans.iter().enumerate() {
        push_attrs(idx as u64, 1, &sp.resource, strs);
        push_attrs(idx as u64, 0, &sp.attrs, strs);
        for ev in &sp.events {
            let ev_idx = ev_span_idx.len() as u64;
            ev_span_idx.push(idx as u64);
            ev_ts.push(ev.ts_ns);
            ev_names.push(strs.intern(&ev.name));
            push_attrs(ev_idx, 2, &ev.attrs, strs);
        }
        for lk in &sp.links {
            let lk_idx = link_parent_idx.len() as u64;
            link_parent_idx.push(idx as u64);
            link_trace_ids.extend_from_slice(&lk.trace_id);
            link_target_span.push(lk.span_id);
            push_attrs(lk_idx, 3, &lk.attrs, strs);
        }
    }

    let mut aw = SectionWriter::new(
        SectionKind::SpanAttrs,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(attr_owner.len())?,
        0,
        zstd_level,
    );
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 0, &attr_owner, false)?;
    aw.add_u64_iter_smart(
        WHOLE_SECTION_GROUP,
        1,
        attr_scope.iter().map(|&v| u64::from(v)),
        false,
    )?;
    aw.add_u64_iter_smart(
        WHOLE_SECTION_GROUP,
        2,
        attr_keys.iter().map(|&v| u64::from(v)),
        false,
    )?;
    aw.add_u64_iter_smart(
        WHOLE_SECTION_GROUP,
        3,
        attr_vals.iter().map(|&v| u64::from(v)),
        false,
    )?;
    let attrs_sec = aw.finish(key)?;

    let ev_ts_deltas = encode_i64_deltas(&ev_ts);
    let mut ew = SectionWriter::new(
        SectionKind::SpanEvents,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(ev_span_idx.len())?,
        ev_ts.first().copied().unwrap_or(0),
        zstd_level,
    );
    ew.add_u64_smart(WHOLE_SECTION_GROUP, 0, &ev_span_idx, false)?;
    ew.add_u64_smart(WHOLE_SECTION_GROUP, 1, &ev_ts_deltas, true)?;
    ew.add_u64_iter_smart(
        WHOLE_SECTION_GROUP,
        2,
        ev_names.iter().map(|&v| u64::from(v)),
        false,
    )?;
    let events_sec = ew.finish(key)?;

    let mut lw = SectionWriter::new(
        SectionKind::SpanLinks,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(link_parent_idx.len())?,
        0,
        zstd_level,
    );
    lw.add_u64_smart(WHOLE_SECTION_GROUP, 0, &link_parent_idx, false)?;
    lw.add_column(
        WHOLE_SECTION_GROUP,
        1,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &link_trace_ids,
    )?;
    lw.add_u64_smart(WHOLE_SECTION_GROUP, 2, &link_target_span, false)?;
    let links_sec = lw.finish(key)?;

    Ok([attrs_sec, events_sec, links_sec])
}

pub fn encode_traces_sections(
    chunk: &TracesChunk,
    key: u64,
    zstd_level: i32,
) -> Result<Vec<EncodedSection>, ObjectError> {
    let mut strs = StringTableBuilder::new();
    let spans_sec = encode_spans_table(&chunk.spans, &mut strs, key, zstd_level)?;
    let [attrs_sec, events_sec, links_sec] =
        encode_span_aux_tables(&chunk.spans, &mut strs, key, zstd_level)?;
    Ok(vec![
        strs.encode_section(SectionKind::SpanStrings, key, zstd_level)?,
        spans_sec,
        attrs_sec,
        events_sec,
        links_sec,
        encode_meta_section(SectionKind::SpanChunkMeta, &chunk.meta, key, zstd_level)?,
    ])
}

pub fn decode_traces_sections(sections: &[RawSection<'_>]) -> Result<TracesChunk, ObjectError> {
    let budget = DecodeBudget::new(MAX_DECOMPRESSED_OBJECT_BYTES);
    decode_traces_sections_budgeted(sections, &budget)
}

fn decode_span_events(
    events_sec: &RawSection<'_>,
    strs: &StringTable,
    spans: &mut [SpanRecord],
    budget: &DecodeBudget,
) -> Result<Vec<(usize, usize)>, ObjectError> {
    let mut ev_loc = Vec::new();
    let er = open_section(events_sec.bytes, SectionKind::SpanEvents, budget)?;
    let en = er.rows as usize;
    if en == 0 {
        return Ok(ev_loc);
    }

    let page = er.read_single_page()?;
    let s_idxs = page
        .column(WHOLE_SECTION_GROUP, 0)?
        .decode_u64(en, Some(budget))?;
    let ts_deltas = page
        .column(WHOLE_SECTION_GROUP, 1)?
        .decode_u64(en, Some(budget))?;
    let names = page
        .column(WHOLE_SECTION_GROUP, 2)?
        .decode_u32(en, Some(budget))?;
    let ts_vals = decode_i64_deltas(&ts_deltas);
    ev_loc.reserve(en);
    for i in 0..en {
        let si = usize::try_from(s_idxs[i])
            .map_err(|_| ObjectError::Layout("event span idx overflow".into()))?;
        let sp = spans
            .get_mut(si)
            .ok_or_else(|| ObjectError::Layout("event span idx out of bounds".into()))?;
        let local_i = sp.events.len();
        sp.events.push(SpanEventRecord {
            ts_ns: ts_vals[i],
            name: strs.get(names[i])?.to_owned(),
            attrs: BTreeMap::new(),
        });
        ev_loc.push((si, local_i));
    }
    Ok(ev_loc)
}

fn decode_span_links(
    links_sec: &RawSection<'_>,
    spans: &mut [SpanRecord],
    budget: &DecodeBudget,
) -> Result<Vec<(usize, usize)>, ObjectError> {
    let mut lk_loc = Vec::new();
    let lr = open_section(links_sec.bytes, SectionKind::SpanLinks, budget)?;
    let ln = lr.rows as usize;
    if ln == 0 {
        return Ok(lk_loc);
    }

    let page = lr.read_single_page()?;
    let parent_indices = page
        .column(WHOLE_SECTION_GROUP, 0)?
        .decode_u64(ln, Some(budget))?;
    let trace_bytes = page.column(WHOLE_SECTION_GROUP, 1)?.data;
    if trace_bytes.len() != ln.saturating_mul(16) {
        return Err(ObjectError::Layout("link trace_id length mismatch".into()));
    }
    let target_spans = page
        .column(WHOLE_SECTION_GROUP, 2)?
        .decode_u64(ln, Some(budget))?;
    lk_loc.reserve(ln);
    for i in 0..ln {
        let si = usize::try_from(parent_indices[i])
            .map_err(|_| ObjectError::Layout("link span idx overflow".into()))?;
        let sp = spans
            .get_mut(si)
            .ok_or_else(|| ObjectError::Layout("link span idx out of bounds".into()))?;
        let mut trace_id = [0_u8; 16];
        trace_id.copy_from_slice(&trace_bytes[i * 16..(i + 1) * 16]);
        let local_i = sp.links.len();
        sp.links.push(SpanLinkRecord {
            trace_id,
            span_id: target_spans[i],
            attrs: BTreeMap::new(),
        });
        lk_loc.push((si, local_i));
    }
    Ok(lk_loc)
}

fn decode_span_attrs(
    attrs_sec: &RawSection<'_>,
    strs: &StringTable,
    spans: &mut [SpanRecord],
    ev_loc: &[(usize, usize)],
    lk_loc: &[(usize, usize)],
    budget: &DecodeBudget,
) -> Result<(), ObjectError> {
    let ar = open_section(attrs_sec.bytes, SectionKind::SpanAttrs, budget)?;
    let an = ar.rows as usize;
    if an == 0 {
        return Ok(());
    }

    let page = ar.read_single_page()?;
    let owners = page
        .column(WHOLE_SECTION_GROUP, 0)?
        .decode_u64(an, Some(budget))?;
    let scopes = page
        .column(WHOLE_SECTION_GROUP, 1)?
        .decode_u8(an, Some(budget))?;
    let keys = page
        .column(WHOLE_SECTION_GROUP, 2)?
        .decode_u32(an, Some(budget))?;
    let vals = page
        .column(WHOLE_SECTION_GROUP, 3)?
        .decode_u32(an, Some(budget))?;
    for i in 0..an {
        let owner = usize::try_from(owners[i])
            .map_err(|_| ObjectError::Layout("span attr owner overflow".into()))?;
        let k = strs.get(keys[i])?.to_owned();
        let v = strs.get(vals[i])?.to_owned();
        match scopes[i] {
            0 => {
                let sp = spans
                    .get_mut(owner)
                    .ok_or_else(|| ObjectError::Layout("span attr idx out of bounds".into()))?;
                sp.attrs.insert(k, v);
            }
            1 => {
                let sp = spans
                    .get_mut(owner)
                    .ok_or_else(|| ObjectError::Layout("span res idx out of bounds".into()))?;
                sp.resource.insert(k, v);
            }
            2 => {
                let &(si, ei) = ev_loc
                    .get(owner)
                    .ok_or_else(|| ObjectError::Layout("event attr idx out of bounds".into()))?;
                spans[si].events[ei].attrs.insert(k, v);
            }
            3 => {
                let &(si, li) = lk_loc
                    .get(owner)
                    .ok_or_else(|| ObjectError::Layout("link attr idx out of bounds".into()))?;
                spans[si].links[li].attrs.insert(k, v);
            }
            other => {
                return Err(ObjectError::UnknownValue {
                    what: "span attr scope",
                    value: u64::from(other),
                });
            }
        }
    }
    Ok(())
}

pub fn decode_traces_sections_budgeted(
    sections: &[RawSection<'_>],
    budget: &DecodeBudget,
) -> Result<TracesChunk, ObjectError> {
    let str_sec = find_section(sections, SectionKind::SpanStrings)?;
    let spans_sec = find_section(sections, SectionKind::Spans)?;
    let attrs_sec = find_section(sections, SectionKind::SpanAttrs)?;
    let events_sec = find_section(sections, SectionKind::SpanEvents)?;
    let links_sec = find_section(sections, SectionKind::SpanLinks)?;
    let meta_sec = find_section(sections, SectionKind::SpanChunkMeta)?;

    let strs = StringTable::decode_section(str_sec, SectionKind::SpanStrings, budget)?;
    let meta = decode_meta_section(meta_sec, SectionKind::SpanChunkMeta, budget)?;
    let mut spans = decode_spans_table(spans_sec, &strs, budget)?;
    let ev_loc = decode_span_events(events_sec, &strs, &mut spans, budget)?;
    let lk_loc = decode_span_links(links_sec, &mut spans, budget)?;
    decode_span_attrs(attrs_sec, &strs, &mut spans, &ev_loc, &lk_loc, budget)?;

    Ok(TracesChunk { meta, spans })
}
