use std::collections::BTreeMap;

use super::{
    LogRecord, LogsChunk, StringTable, StringTableBuilder, count_u32, decode_meta_section,
    encode_meta_section, find_section, open_section,
};
use crate::object::codec::{DecodeBudget, SectionWriter, WHOLE_SECTION_GROUP};
use crate::object::columnar::define_columnar_codec;
use crate::object::tables::TABLE_VERSION;
use crate::object::{
    EncodedSection, MAX_DECOMPRESSED_OBJECT_BYTES, ObjectError, RawSection, SectionKind, TimeUnit,
};

// Logs columnar codec (sections 40..=43)
// ---------------------------------------------------------------------------

define_columnar_codec! {
    telemetry encode_logs_table / decode_log_records {
        section: SectionKind::Logs,
        time_unit: TimeUnit::Ns,
        record: LogRecord,
        base_ts: ts_ns,
        columns: [
            0 => ts_ns: i64_delta,
            1 => observed_ts_ns: i64_rel_zz(ts_ns),
            2 => trace_id: fixed_16,
            3 => span_id: u64,
            4 => pid: u32,
            5 => tid: u32,
            6 => severity: u8,
            7 => severity_text: str,
            8 => event: str,
            9 => body: str,
            10 => service: str,
            11 => env: str,
            12 => version: str,
            13 => process: str,
            14 => container: str,
            15 => namespace: str,
            16 => scope: str,
        ],
        defaults: [
            resource: BTreeMap::new(),
            attrs: BTreeMap::new(),
        ]
    }
}

fn encode_log_attrs_table<'a>(
    records: &'a [LogRecord],
    strs: &mut StringTableBuilder<'a>,
    key: u64,
    zstd_level: i32,
) -> Result<EncodedSection, ObjectError> {
    let mut rec_idx = Vec::new();
    let mut is_res = Vec::new();
    let mut keys = Vec::new();
    let mut vals = Vec::new();

    for (idx, rec) in records.iter().enumerate() {
        for (flag, map) in [(1_u8, &rec.resource), (0_u8, &rec.attrs)] {
            for (k, v) in map {
                rec_idx.push(idx as u64);
                is_res.push(flag);
                keys.push(strs.intern(k));
                vals.push(strs.intern(v));
            }
        }
    }

    let mut aw = SectionWriter::new(
        SectionKind::LogAttrs,
        TABLE_VERSION,
        TimeUnit::Ns,
        count_u32(rec_idx.len())?,
        0,
        zstd_level,
    );
    aw.add_u64_smart(WHOLE_SECTION_GROUP, 0, &rec_idx, false)?;
    aw.add_u64_iter_smart(
        WHOLE_SECTION_GROUP,
        1,
        is_res.iter().map(|&v| u64::from(v)),
        false,
    )?;
    aw.add_u64_iter_smart(
        WHOLE_SECTION_GROUP,
        2,
        keys.iter().map(|&v| u64::from(v)),
        false,
    )?;
    aw.add_u64_iter_smart(
        WHOLE_SECTION_GROUP,
        3,
        vals.iter().map(|&v| u64::from(v)),
        false,
    )?;
    aw.finish(key)
}

pub fn encode_logs_sections(
    chunk: &LogsChunk,
    key: u64,
    zstd_level: i32,
) -> Result<Vec<EncodedSection>, ObjectError> {
    let mut strs = StringTableBuilder::new();
    let logs_sec = encode_logs_table(&chunk.records, &mut strs, key, zstd_level)?;
    let attrs_sec = encode_log_attrs_table(&chunk.records, &mut strs, key, zstd_level)?;
    Ok(vec![
        strs.encode_section(SectionKind::LogStrings, key, zstd_level)?,
        logs_sec,
        attrs_sec,
        encode_meta_section(SectionKind::LogChunkMeta, &chunk.meta, key, zstd_level)?,
    ])
}

pub fn decode_logs_sections(sections: &[RawSection<'_>]) -> Result<LogsChunk, ObjectError> {
    let budget = DecodeBudget::new(MAX_DECOMPRESSED_OBJECT_BYTES);
    decode_logs_sections_budgeted(sections, &budget)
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
