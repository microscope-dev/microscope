use std::collections::BTreeMap;

use super::{
    SpanEventRecord, SpanLinkRecord, SpanRecord, StringTable, StringTableBuilder, TracesChunk,
    count_u32, decode_i64_deltas, decode_meta_section, encode_i64_deltas, encode_meta_section,
    find_section, open_section,
};
use crate::object::codec::{
    Coding, DecodeBudget, NO_KEY_COLUMN, SectionWriter, WHOLE_SECTION_GROUP,
};
use crate::object::tables::TABLE_VERSION;
use crate::object::{
    EncodedSection, MAX_DECOMPRESSED_OBJECT_BYTES, ObjectError, RawSection, SectionKind, TimeUnit,
};

// Traces columnar codec (sections 50..=55)
// ---------------------------------------------------------------------------

struct TraceColumns {
    ts_ns: Vec<i64>,
    durations: Vec<u64>,
    trace_ids: Vec<u8>,
    span_ids: Vec<u64>,
    parent_ids: Vec<u64>,
    pids: Vec<u64>,
    tids: Vec<u64>,
    names: Vec<u64>,
    kinds: Vec<u64>,
    statuses: Vec<u64>,
    status_msgs: Vec<u64>,
    services: Vec<u64>,
    envs: Vec<u64>,
    versions: Vec<u64>,
    processes: Vec<u64>,
    containers: Vec<u64>,
    namespaces: Vec<u64>,
    scopes: Vec<u64>,
    // SpanAttrs scope: 0 = span attrs, 1 = span resource, 2 = event attrs, 3 = link attrs
    attr_owner: Vec<u64>,
    attr_scope: Vec<u64>,
    attr_keys: Vec<u64>,
    attr_vals: Vec<u64>,
    ev_span_idx: Vec<u64>,
    ev_ts: Vec<i64>,
    ev_names: Vec<u64>,
    link_parent_idx: Vec<u64>,
    link_trace_ids: Vec<u8>,
    link_target_span: Vec<u64>,
}

impl TraceColumns {
    fn with_span_capacity(n: usize) -> Self {
        Self {
            ts_ns: Vec::with_capacity(n),
            durations: Vec::with_capacity(n),
            trace_ids: Vec::with_capacity(n * 16),
            span_ids: Vec::with_capacity(n),
            parent_ids: Vec::with_capacity(n),
            pids: Vec::with_capacity(n),
            tids: Vec::with_capacity(n),
            names: Vec::with_capacity(n),
            kinds: Vec::with_capacity(n),
            statuses: Vec::with_capacity(n),
            status_msgs: Vec::with_capacity(n),
            services: Vec::with_capacity(n),
            envs: Vec::with_capacity(n),
            versions: Vec::with_capacity(n),
            processes: Vec::with_capacity(n),
            containers: Vec::with_capacity(n),
            namespaces: Vec::with_capacity(n),
            scopes: Vec::with_capacity(n),
            attr_owner: Vec::new(),
            attr_scope: Vec::new(),
            attr_keys: Vec::new(),
            attr_vals: Vec::new(),
            ev_span_idx: Vec::new(),
            ev_ts: Vec::new(),
            ev_names: Vec::new(),
            link_parent_idx: Vec::new(),
            link_trace_ids: Vec::new(),
            link_target_span: Vec::new(),
        }
    }

    fn push_attrs<'a>(
        &mut self,
        owner: u64,
        scope: u64,
        map: &'a BTreeMap<String, String>,
        strs: &mut StringTableBuilder<'a>,
    ) {
        for (k, v) in map {
            self.attr_owner.push(owner);
            self.attr_scope.push(scope);
            self.attr_keys.push(u64::from(strs.intern(k)));
            self.attr_vals.push(u64::from(strs.intern(v)));
        }
    }
}

fn collect_trace_columns<'a>(
    spans: &'a [SpanRecord],
    strs: &mut StringTableBuilder<'a>,
) -> TraceColumns {
    let mut cols = TraceColumns::with_span_capacity(spans.len());

    for (idx, sp) in spans.iter().enumerate() {
        cols.ts_ns.push(sp.ts_ns);
        cols.durations.push(sp.duration_ns);
        cols.trace_ids.extend_from_slice(&sp.trace_id);
        cols.span_ids.push(sp.span_id);
        cols.parent_ids.push(sp.parent_span_id);
        cols.pids.push(u64::from(sp.pid));
        cols.tids.push(u64::from(sp.tid));
        cols.names.push(u64::from(strs.intern(&sp.name)));
        cols.kinds.push(u64::from(sp.kind));
        cols.statuses.push(u64::from(sp.status));
        cols.status_msgs
            .push(u64::from(strs.intern(&sp.status_message)));
        cols.services.push(u64::from(strs.intern(&sp.service)));
        cols.envs.push(u64::from(strs.intern(&sp.env)));
        cols.versions.push(u64::from(strs.intern(&sp.version)));
        cols.processes.push(u64::from(strs.intern(&sp.process)));
        cols.containers.push(u64::from(strs.intern(&sp.container)));
        cols.namespaces.push(u64::from(strs.intern(&sp.namespace)));
        cols.scopes.push(u64::from(strs.intern(&sp.scope)));

        cols.push_attrs(idx as u64, 1, &sp.resource, strs);
        cols.push_attrs(idx as u64, 0, &sp.attrs, strs);
        for ev in &sp.events {
            let ev_idx = cols.ev_span_idx.len() as u64;
            cols.ev_span_idx.push(idx as u64);
            cols.ev_ts.push(ev.ts_ns);
            cols.ev_names.push(u64::from(strs.intern(&ev.name)));
            cols.push_attrs(ev_idx, 2, &ev.attrs, strs);
        }
        for lk in &sp.links {
            let lk_idx = cols.link_parent_idx.len() as u64;
            cols.link_parent_idx.push(idx as u64);
            cols.link_trace_ids.extend_from_slice(&lk.trace_id);
            cols.link_target_span.push(lk.span_id);
            cols.push_attrs(lk_idx, 3, &lk.attrs, strs);
        }
    }
    cols
}

fn encode_spans_table(
    cols: &TraceColumns,
    key: u64,
    zstd_level: i32,
) -> Result<EncodedSection, ObjectError> {
    let base_ts = cols.ts_ns.first().copied().unwrap_or(0);
    let ts_deltas = encode_i64_deltas(&cols.ts_ns);
    let mut w = SectionWriter::new(
        SectionKind::Spans,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(cols.ts_ns.len())?,
        base_ts,
        zstd_level,
    );
    w.add_u64_smart(WHOLE_SECTION_GROUP, 0, &ts_deltas, true)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 1, &cols.durations, false)?;
    w.add_column(
        WHOLE_SECTION_GROUP,
        2,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &cols.trace_ids,
    )?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 3, &cols.span_ids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 4, &cols.parent_ids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 5, &cols.pids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 6, &cols.tids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 7, &cols.names, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 8, &cols.kinds, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 9, &cols.statuses, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 10, &cols.status_msgs, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 11, &cols.services, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 12, &cols.envs, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 13, &cols.versions, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 14, &cols.processes, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 15, &cols.containers, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 16, &cols.namespaces, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 17, &cols.scopes, false)?;
    w.finish(key)
}

fn encode_span_aux_tables(
    cols: &TraceColumns,
    key: u64,
    zstd_level: i32,
) -> Result<[EncodedSection; 3], ObjectError> {
    let mut aw = SectionWriter::new(
        SectionKind::SpanAttrs,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(cols.attr_owner.len())?,
        0,
        zstd_level,
    );
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 0, &cols.attr_owner, false)?;
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 1, &cols.attr_scope, false)?;
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 2, &cols.attr_keys, false)?;
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 3, &cols.attr_vals, false)?;
    let attrs_sec = aw.finish(key)?;

    let ev_ts_deltas = encode_i64_deltas(&cols.ev_ts);
    let mut ew = SectionWriter::new(
        SectionKind::SpanEvents,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(cols.ev_span_idx.len())?,
        cols.ev_ts.first().copied().unwrap_or(0),
        zstd_level,
    );
    ew.add_u64_smart(WHOLE_SECTION_GROUP, 0, &cols.ev_span_idx, false)?;
    ew.add_u64_smart(WHOLE_SECTION_GROUP, 1, &ev_ts_deltas, true)?;
    ew.add_u64_smart(WHOLE_SECTION_GROUP, 2, &cols.ev_names, false)?;
    let events_sec = ew.finish(key)?;

    let mut lw = SectionWriter::new(
        SectionKind::SpanLinks,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(cols.link_parent_idx.len())?,
        0,
        zstd_level,
    );
    lw.add_u64_smart(WHOLE_SECTION_GROUP, 0, &cols.link_parent_idx, false)?;
    lw.add_column(
        WHOLE_SECTION_GROUP,
        1,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &cols.link_trace_ids,
    )?;
    lw.add_u64_smart(WHOLE_SECTION_GROUP, 2, &cols.link_target_span, false)?;
    let links_sec = lw.finish(key)?;

    Ok([attrs_sec, events_sec, links_sec])
}

pub fn encode_traces_sections(
    chunk: &TracesChunk,
    key: u64,
    zstd_level: i32,
) -> Result<Vec<EncodedSection>, ObjectError> {
    let mut strs = StringTableBuilder::new();
    let cols = collect_trace_columns(&chunk.spans, &mut strs);
    let [attrs_sec, events_sec, links_sec] = encode_span_aux_tables(&cols, key, zstd_level)?;
    Ok(vec![
        strs.encode_section(SectionKind::SpanStrings, key, zstd_level)?,
        encode_spans_table(&cols, key, zstd_level)?,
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

fn decode_spans_table(
    spans_sec: &RawSection<'_>,
    strs: &StringTable,
    budget: &DecodeBudget,
) -> Result<Vec<SpanRecord>, ObjectError> {
    let reader = open_section(spans_sec.bytes, SectionKind::Spans, budget)?;
    let n = reader.rows as usize;
    let mut spans = Vec::with_capacity(n);
    if n == 0 {
        return Ok(spans);
    }

    let page = reader.read_single_page()?;
    let ts_deltas = page
        .column(WHOLE_SECTION_GROUP, 0)?
        .decode_u64(n, Some(budget))?;
    let durations = page
        .column(WHOLE_SECTION_GROUP, 1)?
        .decode_u64(n, Some(budget))?;
    let trace_bytes = page.column(WHOLE_SECTION_GROUP, 2)?.data;
    if trace_bytes.len() != n.saturating_mul(16) {
        return Err(ObjectError::Layout("span trace_id length mismatch".into()));
    }
    let span_ids = page
        .column(WHOLE_SECTION_GROUP, 3)?
        .decode_u64(n, Some(budget))?;
    let parent_ids = page
        .column(WHOLE_SECTION_GROUP, 4)?
        .decode_u64(n, Some(budget))?;
    let pids = page
        .column(WHOLE_SECTION_GROUP, 5)?
        .decode_u32(n, Some(budget))?;
    let tids = page
        .column(WHOLE_SECTION_GROUP, 6)?
        .decode_u32(n, Some(budget))?;
    let names = page
        .column(WHOLE_SECTION_GROUP, 7)?
        .decode_u32(n, Some(budget))?;
    let kinds = page
        .column(WHOLE_SECTION_GROUP, 8)?
        .decode_u8(n, Some(budget))?;
    let statuses = page
        .column(WHOLE_SECTION_GROUP, 9)?
        .decode_u8(n, Some(budget))?;
    let status_msgs = page
        .column(WHOLE_SECTION_GROUP, 10)?
        .decode_u32(n, Some(budget))?;
    let services = page
        .column(WHOLE_SECTION_GROUP, 11)?
        .decode_u32(n, Some(budget))?;
    let envs = page
        .column(WHOLE_SECTION_GROUP, 12)?
        .decode_u32(n, Some(budget))?;
    let versions = page
        .column(WHOLE_SECTION_GROUP, 13)?
        .decode_u32(n, Some(budget))?;
    let processes = page
        .column(WHOLE_SECTION_GROUP, 14)?
        .decode_u32(n, Some(budget))?;
    let containers = page
        .column(WHOLE_SECTION_GROUP, 15)?
        .decode_u32(n, Some(budget))?;
    let namespaces = page
        .column(WHOLE_SECTION_GROUP, 16)?
        .decode_u32(n, Some(budget))?;
    let scopes = page
        .column(WHOLE_SECTION_GROUP, 17)?
        .decode_u32(n, Some(budget))?;

    let ts_vals = decode_i64_deltas(&ts_deltas);
    budget.take(n.saturating_mul(size_of::<SpanRecord>()))?;
    for i in 0..n {
        let mut trace_id = [0_u8; 16];
        trace_id.copy_from_slice(&trace_bytes[i * 16..(i + 1) * 16]);
        spans.push(SpanRecord {
            ts_ns: ts_vals[i],
            duration_ns: durations[i],
            trace_id,
            span_id: span_ids[i],
            parent_span_id: parent_ids[i],
            pid: pids[i],
            tid: tids[i],
            name: strs.get(names[i])?.to_owned(),
            kind: kinds[i],
            status: statuses[i],
            status_message: strs.get(status_msgs[i])?.to_owned(),
            service: strs.get(services[i])?.to_owned(),
            env: strs.get(envs[i])?.to_owned(),
            version: strs.get(versions[i])?.to_owned(),
            process: strs.get(processes[i])?.to_owned(),
            container: strs.get(containers[i])?.to_owned(),
            namespace: strs.get(namespaces[i])?.to_owned(),
            scope: strs.get(scopes[i])?.to_owned(),
            resource: BTreeMap::new(),
            attrs: BTreeMap::new(),
            events: Vec::new(),
            links: Vec::new(),
        });
    }
    Ok(spans)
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
