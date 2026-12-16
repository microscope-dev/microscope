#![allow(clippy::too_many_lines)]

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

pub fn encode_traces_sections(
    chunk: &TracesChunk,
    key: u64,
    zstd_level: i32,
) -> Result<Vec<EncodedSection>, ObjectError> {
    let mut strs = StringTableBuilder::new();
    let n = chunk.spans.len();

    let mut ts_ns = Vec::with_capacity(n);
    let mut durations = Vec::with_capacity(n);
    let mut trace_ids = Vec::with_capacity(n * 16);
    let mut span_ids = Vec::with_capacity(n);
    let mut parent_ids = Vec::with_capacity(n);
    let mut pids = Vec::with_capacity(n);
    let mut tids = Vec::with_capacity(n);
    let mut names = Vec::with_capacity(n);
    let mut kinds = Vec::with_capacity(n);
    let mut statuses = Vec::with_capacity(n);
    let mut status_msgs = Vec::with_capacity(n);
    let mut services = Vec::with_capacity(n);
    let mut envs = Vec::with_capacity(n);
    let mut versions = Vec::with_capacity(n);
    let mut processes = Vec::with_capacity(n);
    let mut containers = Vec::with_capacity(n);
    let mut namespaces = Vec::with_capacity(n);
    let mut scopes = Vec::with_capacity(n);

    // SpanAttrs scope: 0 = span attrs, 1 = span resource, 2 = event attrs, 3 = link attrs
    let mut attr_owner = Vec::new();
    let mut attr_scope = Vec::new();
    let mut attr_keys = Vec::new();
    let mut attr_vals = Vec::new();

    let mut ev_span_idx = Vec::new();
    let mut ev_ts = Vec::new();
    let mut ev_names = Vec::new();

    let mut link_parent_idx = Vec::new();
    let mut link_trace_ids = Vec::new();
    let mut link_target_span = Vec::new();

    for (idx, sp) in chunk.spans.iter().enumerate() {
        ts_ns.push(sp.ts_ns);
        durations.push(sp.duration_ns);
        trace_ids.extend_from_slice(&sp.trace_id);
        span_ids.push(sp.span_id);
        parent_ids.push(sp.parent_span_id);
        pids.push(u64::from(sp.pid));
        tids.push(u64::from(sp.tid));
        names.push(u64::from(strs.intern(&sp.name)));
        kinds.push(u64::from(sp.kind));
        statuses.push(u64::from(sp.status));
        status_msgs.push(u64::from(strs.intern(&sp.status_message)));
        services.push(u64::from(strs.intern(&sp.service)));
        envs.push(u64::from(strs.intern(&sp.env)));
        versions.push(u64::from(strs.intern(&sp.version)));
        processes.push(u64::from(strs.intern(&sp.process)));
        containers.push(u64::from(strs.intern(&sp.container)));
        namespaces.push(u64::from(strs.intern(&sp.namespace)));
        scopes.push(u64::from(strs.intern(&sp.scope)));

        for (k, v) in &sp.resource {
            attr_owner.push(idx as u64);
            attr_scope.push(1_u64);
            attr_keys.push(u64::from(strs.intern(k)));
            attr_vals.push(u64::from(strs.intern(v)));
        }
        for (k, v) in &sp.attrs {
            attr_owner.push(idx as u64);
            attr_scope.push(0_u64);
            attr_keys.push(u64::from(strs.intern(k)));
            attr_vals.push(u64::from(strs.intern(v)));
        }
        for ev in &sp.events {
            let ev_idx = ev_span_idx.len() as u64;
            ev_span_idx.push(idx as u64);
            ev_ts.push(ev.ts_ns);
            ev_names.push(u64::from(strs.intern(&ev.name)));
            for (k, v) in &ev.attrs {
                attr_owner.push(ev_idx);
                attr_scope.push(2_u64);
                attr_keys.push(u64::from(strs.intern(k)));
                attr_vals.push(u64::from(strs.intern(v)));
            }
        }
        for lk in &sp.links {
            let lk_idx = link_parent_idx.len() as u64;
            link_parent_idx.push(idx as u64);
            link_trace_ids.extend_from_slice(&lk.trace_id);
            link_target_span.push(lk.span_id);
            for (k, v) in &lk.attrs {
                attr_owner.push(lk_idx);
                attr_scope.push(3_u64);
                attr_keys.push(u64::from(strs.intern(k)));
                attr_vals.push(u64::from(strs.intern(v)));
            }
        }
    }

    let mut sections = Vec::with_capacity(6);
    sections.push(strs.encode_section(SectionKind::SpanStrings, key, zstd_level)?);

    let base_ts = ts_ns.first().copied().unwrap_or(0);
    let ts_deltas = encode_i64_deltas(&ts_ns);
    let mut w = SectionWriter::new(
        SectionKind::Spans,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(n)?,
        base_ts,
        zstd_level,
    );
    w.add_u64_smart(WHOLE_SECTION_GROUP, 0, &ts_deltas, true)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 1, &durations, false)?;
    w.add_column(
        WHOLE_SECTION_GROUP,
        2,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &trace_ids,
    )?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 3, &span_ids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 4, &parent_ids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 5, &pids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 6, &tids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 7, &names, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 8, &kinds, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 9, &statuses, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 10, &status_msgs, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 11, &services, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 12, &envs, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 13, &versions, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 14, &processes, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 15, &containers, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 16, &namespaces, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 17, &scopes, false)?;
    sections.push(w.finish(key)?);

    let mut aw = SectionWriter::new(
        SectionKind::SpanAttrs,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(attr_owner.len())?,
        0,
        zstd_level,
    );
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 0, &attr_owner, false)?;
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 1, &attr_scope, false)?;
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 2, &attr_keys, false)?;
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 3, &attr_vals, false)?;
    sections.push(aw.finish(key)?);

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
    ew.add_u64_smart(WHOLE_SECTION_GROUP, 2, &ev_names, false)?;
    sections.push(ew.finish(key)?);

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
    sections.push(lw.finish(key)?);

    sections.push(encode_meta_section(
        SectionKind::SpanChunkMeta,
        &chunk.meta,
        key,
        zstd_level,
    )?);
    Ok(sections)
}

pub fn decode_traces_sections(sections: &[RawSection<'_>]) -> Result<TracesChunk, ObjectError> {
    let budget = DecodeBudget::new(MAX_DECOMPRESSED_OBJECT_BYTES);
    decode_traces_sections_budgeted(sections, &budget)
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

    let reader = open_section(spans_sec.bytes, SectionKind::Spans, budget)?;
    let n = reader.rows as usize;
    let mut spans = Vec::with_capacity(n);
    if n > 0 {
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
    }

    // Decode events and keep flat (span_idx, event_local_idx) index for attaching event attrs.
    let mut ev_loc: Vec<(usize, usize)> = Vec::new();
    let er = open_section(events_sec.bytes, SectionKind::SpanEvents, budget)?;
    let en = er.rows as usize;
    if en > 0 {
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
    }

    // Decode links and keep flat (span_idx, link_local_idx) index for attaching link attrs.
    let mut lk_loc: Vec<(usize, usize)> = Vec::new();
    let lr = open_section(links_sec.bytes, SectionKind::SpanLinks, budget)?;
    let ln = lr.rows as usize;
    if ln > 0 {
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
    }

    let ar = open_section(attrs_sec.bytes, SectionKind::SpanAttrs, budget)?;
    let an = ar.rows as usize;
    if an > 0 {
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
                    let &(si, ei) = ev_loc.get(owner).ok_or_else(|| {
                        ObjectError::Layout("event attr idx out of bounds".into())
                    })?;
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
    }

    Ok(TracesChunk { meta, spans })
}

// ---------------------------------------------------------------------------
