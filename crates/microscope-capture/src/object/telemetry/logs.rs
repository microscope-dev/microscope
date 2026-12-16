#![allow(clippy::too_many_lines)]

use std::collections::BTreeMap;

use super::{
    LogRecord, LogsChunk, StringTable, StringTableBuilder, count_u32, decode_i64_deltas,
    decode_meta_section, encode_i64_deltas, encode_meta_section, find_section, open_section,
};
use crate::object::codec::{
    Coding, DecodeBudget, NO_KEY_COLUMN, SectionWriter, WHOLE_SECTION_GROUP, zigzag_decode,
    zigzag_encode,
};
use crate::object::tables::TABLE_VERSION;
use crate::object::{
    EncodedSection, MAX_DECOMPRESSED_OBJECT_BYTES, ObjectError, RawSection, SectionKind, TimeUnit,
};

// Logs columnar codec (sections 40..=43)
// ---------------------------------------------------------------------------

pub fn encode_logs_sections(
    chunk: &LogsChunk,
    key: u64,
    zstd_level: i32,
) -> Result<Vec<EncodedSection>, ObjectError> {
    let mut strs = StringTableBuilder::new();
    let n = chunk.records.len();

    let mut ts_ns = Vec::with_capacity(n);
    let mut obs_delta = Vec::with_capacity(n);
    let mut trace_ids = Vec::with_capacity(n * 16);
    let mut span_ids = Vec::with_capacity(n);
    let mut pids = Vec::with_capacity(n);
    let mut tids = Vec::with_capacity(n);
    let mut severities = Vec::with_capacity(n);
    let mut sev_texts = Vec::with_capacity(n);
    let mut events = Vec::with_capacity(n);
    let mut bodies = Vec::with_capacity(n);
    let mut services = Vec::with_capacity(n);
    let mut envs = Vec::with_capacity(n);
    let mut versions = Vec::with_capacity(n);
    let mut processes = Vec::with_capacity(n);
    let mut containers = Vec::with_capacity(n);
    let mut namespaces = Vec::with_capacity(n);
    let mut scopes = Vec::with_capacity(n);

    let mut attr_rec_idx = Vec::new();
    let mut attr_is_res = Vec::new();
    let mut attr_keys = Vec::new();
    let mut attr_vals = Vec::new();

    for (idx, rec) in chunk.records.iter().enumerate() {
        ts_ns.push(rec.ts_ns);
        obs_delta.push(zigzag_encode(rec.observed_ts_ns.saturating_sub(rec.ts_ns)));
        trace_ids.extend_from_slice(&rec.trace_id);
        span_ids.push(rec.span_id);
        pids.push(u64::from(rec.pid));
        tids.push(u64::from(rec.tid));
        severities.push(u64::from(rec.severity));
        sev_texts.push(u64::from(strs.intern(&rec.severity_text)));
        events.push(u64::from(strs.intern(&rec.event)));
        bodies.push(u64::from(strs.intern(&rec.body)));
        services.push(u64::from(strs.intern(&rec.service)));
        envs.push(u64::from(strs.intern(&rec.env)));
        versions.push(u64::from(strs.intern(&rec.version)));
        processes.push(u64::from(strs.intern(&rec.process)));
        containers.push(u64::from(strs.intern(&rec.container)));
        namespaces.push(u64::from(strs.intern(&rec.namespace)));
        scopes.push(u64::from(strs.intern(&rec.scope)));

        for (k, v) in &rec.resource {
            attr_rec_idx.push(idx as u64);
            attr_is_res.push(1_u64);
            attr_keys.push(u64::from(strs.intern(k)));
            attr_vals.push(u64::from(strs.intern(v)));
        }
        for (k, v) in &rec.attrs {
            attr_rec_idx.push(idx as u64);
            attr_is_res.push(0_u64);
            attr_keys.push(u64::from(strs.intern(k)));
            attr_vals.push(u64::from(strs.intern(v)));
        }
    }

    let mut sections = Vec::with_capacity(4);
    sections.push(strs.encode_section(SectionKind::LogStrings, key, zstd_level)?);

    let base_ts = ts_ns.first().copied().unwrap_or(0);
    let ts_deltas = encode_i64_deltas(&ts_ns);
    let mut w = SectionWriter::new(
        SectionKind::Logs,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(n)?,
        base_ts,
        zstd_level,
    );
    w.add_u64_smart(WHOLE_SECTION_GROUP, 0, &ts_deltas, true)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 1, &obs_delta, false)?;
    w.add_column(
        WHOLE_SECTION_GROUP,
        2,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &trace_ids,
    )?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 3, &span_ids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 4, &pids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 5, &tids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 6, &severities, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 7, &sev_texts, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 8, &events, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 9, &bodies, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 10, &services, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 11, &envs, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 12, &versions, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 13, &processes, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 14, &containers, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 15, &namespaces, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 16, &scopes, false)?;
    sections.push(w.finish(key)?);

    let mut aw = SectionWriter::new(
        SectionKind::LogAttrs,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(attr_rec_idx.len())?,
        0,
        zstd_level,
    );
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 0, &attr_rec_idx, false)?;
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 1, &attr_is_res, false)?;
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 2, &attr_keys, false)?;
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 3, &attr_vals, false)?;
    sections.push(aw.finish(key)?);

    sections.push(encode_meta_section(
        SectionKind::LogChunkMeta,
        &chunk.meta,
        key,
        zstd_level,
    )?);
    Ok(sections)
}

pub fn decode_logs_sections(sections: &[RawSection<'_>]) -> Result<LogsChunk, ObjectError> {
    let budget = DecodeBudget::new(MAX_DECOMPRESSED_OBJECT_BYTES);
    decode_logs_sections_budgeted(sections, &budget)
}

pub fn decode_logs_sections_budgeted(
    sections: &[RawSection<'_>],
    budget: &DecodeBudget,
) -> Result<LogsChunk, ObjectError> {
    let str_sec = find_section(sections, SectionKind::LogStrings)?;
    let logs_sec = find_section(sections, SectionKind::Logs)?;
    let attrs_sec = find_section(sections, SectionKind::LogAttrs)?;
    let meta_sec = find_section(sections, SectionKind::LogChunkMeta)?;

    let strs = StringTable::decode_section(str_sec, SectionKind::LogStrings, budget)?;
    let meta = decode_meta_section(meta_sec, SectionKind::LogChunkMeta, budget)?;

    let reader = open_section(logs_sec.bytes, SectionKind::Logs, budget)?;
    let n = reader.rows as usize;
    let mut records = Vec::with_capacity(n);
    if n > 0 {
        let page = reader.read_single_page()?;
        let ts_deltas = page
            .column(WHOLE_SECTION_GROUP, 0)?
            .decode_u64(n, Some(budget))?;
        let obs_deltas = page
            .column(WHOLE_SECTION_GROUP, 1)?
            .decode_u64(n, Some(budget))?;
        let trace_bytes = page.column(WHOLE_SECTION_GROUP, 2)?.data;
        if trace_bytes.len() != n.saturating_mul(16) {
            return Err(ObjectError::Layout(
                "trace_id column byte length mismatch".into(),
            ));
        }
        let span_ids = page
            .column(WHOLE_SECTION_GROUP, 3)?
            .decode_u64(n, Some(budget))?;
        let pids = page
            .column(WHOLE_SECTION_GROUP, 4)?
            .decode_u32(n, Some(budget))?;
        let tids = page
            .column(WHOLE_SECTION_GROUP, 5)?
            .decode_u32(n, Some(budget))?;
        let severities = page
            .column(WHOLE_SECTION_GROUP, 6)?
            .decode_u8(n, Some(budget))?;
        let sev_texts = page
            .column(WHOLE_SECTION_GROUP, 7)?
            .decode_u32(n, Some(budget))?;
        let events = page
            .column(WHOLE_SECTION_GROUP, 8)?
            .decode_u32(n, Some(budget))?;
        let bodies = page
            .column(WHOLE_SECTION_GROUP, 9)?
            .decode_u32(n, Some(budget))?;
        let services = page
            .column(WHOLE_SECTION_GROUP, 10)?
            .decode_u32(n, Some(budget))?;
        let envs = page
            .column(WHOLE_SECTION_GROUP, 11)?
            .decode_u32(n, Some(budget))?;
        let versions = page
            .column(WHOLE_SECTION_GROUP, 12)?
            .decode_u32(n, Some(budget))?;
        let processes = page
            .column(WHOLE_SECTION_GROUP, 13)?
            .decode_u32(n, Some(budget))?;
        let containers = page
            .column(WHOLE_SECTION_GROUP, 14)?
            .decode_u32(n, Some(budget))?;
        let namespaces = page
            .column(WHOLE_SECTION_GROUP, 15)?
            .decode_u32(n, Some(budget))?;
        let scopes = page
            .column(WHOLE_SECTION_GROUP, 16)?
            .decode_u32(n, Some(budget))?;

        let ts_vals = decode_i64_deltas(&ts_deltas);
        budget.take(n.saturating_mul(size_of::<LogRecord>()))?;
        for i in 0..n {
            let mut trace_id = [0_u8; 16];
            trace_id.copy_from_slice(&trace_bytes[i * 16..(i + 1) * 16]);
            let ts = ts_vals[i];
            let obs = ts.saturating_add(zigzag_decode(obs_deltas[i]));
            records.push(LogRecord {
                ts_ns: ts,
                observed_ts_ns: obs,
                trace_id,
                span_id: span_ids[i],
                pid: pids[i],
                tid: tids[i],
                severity: severities[i],
                severity_text: strs.get(sev_texts[i])?.to_owned(),
                event: strs.get(events[i])?.to_owned(),
                body: strs.get(bodies[i])?.to_owned(),
                service: strs.get(services[i])?.to_owned(),
                env: strs.get(envs[i])?.to_owned(),
                version: strs.get(versions[i])?.to_owned(),
                process: strs.get(processes[i])?.to_owned(),
                container: strs.get(containers[i])?.to_owned(),
                namespace: strs.get(namespaces[i])?.to_owned(),
                scope: strs.get(scopes[i])?.to_owned(),
                resource: BTreeMap::new(),
                attrs: BTreeMap::new(),
            });
        }
    }

    let ar = open_section(attrs_sec.bytes, SectionKind::LogAttrs, budget)?;
    let an = ar.rows as usize;
    if an > 0 {
        let page = ar.read_single_page()?;
        let idxs = page
            .column(WHOLE_SECTION_GROUP, 0)?
            .decode_u64(an, Some(budget))?;
        let is_res = page
            .column(WHOLE_SECTION_GROUP, 1)?
            .decode_u8(an, Some(budget))?;
        let keys = page
            .column(WHOLE_SECTION_GROUP, 2)?
            .decode_u32(an, Some(budget))?;
        let vals = page
            .column(WHOLE_SECTION_GROUP, 3)?
            .decode_u32(an, Some(budget))?;
        for i in 0..an {
            let rec_i = usize::try_from(idxs[i])
                .map_err(|_| ObjectError::Layout("log attr index overflow".into()))?;
            let rec = records
                .get_mut(rec_i)
                .ok_or_else(|| ObjectError::Layout("log attr index out of bounds".into()))?;
            let k = strs.get(keys[i])?.to_owned();
            let v = strs.get(vals[i])?.to_owned();
            if is_res[i] != 0 {
                rec.resource.insert(k, v);
            } else {
                rec.attrs.insert(k, v);
            }
        }
    }

    Ok(LogsChunk { meta, records })
}

// ---------------------------------------------------------------------------
