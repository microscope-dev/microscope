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

struct LogColumns {
    ts_ns: Vec<i64>,
    obs_delta: Vec<u64>,
    trace_ids: Vec<u8>,
    span_ids: Vec<u64>,
    pids: Vec<u64>,
    tids: Vec<u64>,
    severities: Vec<u64>,
    sev_texts: Vec<u64>,
    events: Vec<u64>,
    bodies: Vec<u64>,
    services: Vec<u64>,
    envs: Vec<u64>,
    versions: Vec<u64>,
    processes: Vec<u64>,
    containers: Vec<u64>,
    namespaces: Vec<u64>,
    scopes: Vec<u64>,
    attr_rec_idx: Vec<u64>,
    attr_is_res: Vec<u64>,
    attr_keys: Vec<u64>,
    attr_vals: Vec<u64>,
}

fn collect_log_columns<'a>(
    records: &'a [LogRecord],
    strs: &mut StringTableBuilder<'a>,
) -> LogColumns {
    let n = records.len();
    let mut cols = LogColumns {
        ts_ns: Vec::with_capacity(n),
        obs_delta: Vec::with_capacity(n),
        trace_ids: Vec::with_capacity(n * 16),
        span_ids: Vec::with_capacity(n),
        pids: Vec::with_capacity(n),
        tids: Vec::with_capacity(n),
        severities: Vec::with_capacity(n),
        sev_texts: Vec::with_capacity(n),
        events: Vec::with_capacity(n),
        bodies: Vec::with_capacity(n),
        services: Vec::with_capacity(n),
        envs: Vec::with_capacity(n),
        versions: Vec::with_capacity(n),
        processes: Vec::with_capacity(n),
        containers: Vec::with_capacity(n),
        namespaces: Vec::with_capacity(n),
        scopes: Vec::with_capacity(n),
        attr_rec_idx: Vec::new(),
        attr_is_res: Vec::new(),
        attr_keys: Vec::new(),
        attr_vals: Vec::new(),
    };

    for (idx, rec) in records.iter().enumerate() {
        cols.ts_ns.push(rec.ts_ns);
        cols.obs_delta
            .push(zigzag_encode(rec.observed_ts_ns.saturating_sub(rec.ts_ns)));
        cols.trace_ids.extend_from_slice(&rec.trace_id);
        cols.span_ids.push(rec.span_id);
        cols.pids.push(u64::from(rec.pid));
        cols.tids.push(u64::from(rec.tid));
        cols.severities.push(u64::from(rec.severity));
        cols.sev_texts
            .push(u64::from(strs.intern(&rec.severity_text)));
        cols.events.push(u64::from(strs.intern(&rec.event)));
        cols.bodies.push(u64::from(strs.intern(&rec.body)));
        cols.services.push(u64::from(strs.intern(&rec.service)));
        cols.envs.push(u64::from(strs.intern(&rec.env)));
        cols.versions.push(u64::from(strs.intern(&rec.version)));
        cols.processes.push(u64::from(strs.intern(&rec.process)));
        cols.containers.push(u64::from(strs.intern(&rec.container)));
        cols.namespaces.push(u64::from(strs.intern(&rec.namespace)));
        cols.scopes.push(u64::from(strs.intern(&rec.scope)));

        for (k, v) in &rec.resource {
            cols.attr_rec_idx.push(idx as u64);
            cols.attr_is_res.push(1_u64);
            cols.attr_keys.push(u64::from(strs.intern(k)));
            cols.attr_vals.push(u64::from(strs.intern(v)));
        }
        for (k, v) in &rec.attrs {
            cols.attr_rec_idx.push(idx as u64);
            cols.attr_is_res.push(0_u64);
            cols.attr_keys.push(u64::from(strs.intern(k)));
            cols.attr_vals.push(u64::from(strs.intern(v)));
        }
    }
    cols
}

fn encode_logs_table(
    cols: &LogColumns,
    key: u64,
    zstd_level: i32,
) -> Result<EncodedSection, ObjectError> {
    let base_ts = cols.ts_ns.first().copied().unwrap_or(0);
    let ts_deltas = encode_i64_deltas(&cols.ts_ns);
    let mut w = SectionWriter::new(
        SectionKind::Logs,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(cols.ts_ns.len())?,
        base_ts,
        zstd_level,
    );
    w.add_u64_smart(WHOLE_SECTION_GROUP, 0, &ts_deltas, true)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 1, &cols.obs_delta, false)?;
    w.add_column(
        WHOLE_SECTION_GROUP,
        2,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &cols.trace_ids,
    )?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 3, &cols.span_ids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 4, &cols.pids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 5, &cols.tids, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 6, &cols.severities, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 7, &cols.sev_texts, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 8, &cols.events, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 9, &cols.bodies, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 10, &cols.services, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 11, &cols.envs, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 12, &cols.versions, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 13, &cols.processes, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 14, &cols.containers, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 15, &cols.namespaces, false)?;
    w.add_u64_smart(WHOLE_SECTION_GROUP, 16, &cols.scopes, false)?;
    w.finish(key)
}

fn encode_log_attrs_table(
    cols: &LogColumns,
    key: u64,
    zstd_level: i32,
) -> Result<EncodedSection, ObjectError> {
    let mut aw = SectionWriter::new(
        SectionKind::LogAttrs,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(cols.attr_rec_idx.len())?,
        0,
        zstd_level,
    );
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 0, &cols.attr_rec_idx, false)?;
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 1, &cols.attr_is_res, false)?;
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 2, &cols.attr_keys, false)?;
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 3, &cols.attr_vals, false)?;
    aw.finish(key)
}

pub fn encode_logs_sections(
    chunk: &LogsChunk,
    key: u64,
    zstd_level: i32,
) -> Result<Vec<EncodedSection>, ObjectError> {
    let mut strs = StringTableBuilder::new();
    let cols = collect_log_columns(&chunk.records, &mut strs);
    Ok(vec![
        strs.encode_section(SectionKind::LogStrings, key, zstd_level)?,
        encode_logs_table(&cols, key, zstd_level)?,
        encode_log_attrs_table(&cols, key, zstd_level)?,
        encode_meta_section(SectionKind::LogChunkMeta, &chunk.meta, key, zstd_level)?,
    ])
}

pub fn decode_logs_sections(sections: &[RawSection<'_>]) -> Result<LogsChunk, ObjectError> {
    let budget = DecodeBudget::new(MAX_DECOMPRESSED_OBJECT_BYTES);
    decode_logs_sections_budgeted(sections, &budget)
}

fn decode_log_records(
    logs_sec: &RawSection<'_>,
    strs: &StringTable,
    budget: &DecodeBudget,
) -> Result<Vec<LogRecord>, ObjectError> {
    let reader = open_section(logs_sec.bytes, SectionKind::Logs, budget)?;
    let n = reader.rows as usize;
    let mut records = Vec::with_capacity(n);
    if n == 0 {
        return Ok(records);
    }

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
    Ok(records)
}

fn decode_log_attrs(
    attrs_sec: &RawSection<'_>,
    strs: &StringTable,
    records: &mut [LogRecord],
    budget: &DecodeBudget,
) -> Result<(), ObjectError> {
    let ar = open_section(attrs_sec.bytes, SectionKind::LogAttrs, budget)?;
    let an = ar.rows as usize;
    if an == 0 {
        return Ok(());
    }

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
    Ok(())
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
    let mut records = decode_log_records(logs_sec, &strs, budget)?;
    decode_log_attrs(attrs_sec, &strs, &mut records, budget)?;

    Ok(LogsChunk { meta, records })
}
