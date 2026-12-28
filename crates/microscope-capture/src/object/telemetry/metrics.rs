use super::{
    MetricHistogramRecord, MetricPointRecord, MetricSeriesRecord, MetricsChunk, StringTable,
    StringTableBuilder, count_u32, decode_i64_deltas, decode_meta_section, encode_i64_deltas,
    encode_meta_section, find_section, open_section, read_f64_slice, read_kv_map, read_u64_slice,
    write_f64_slice, write_kv_map, write_u64_slice,
};
use crate::object::codec::{
    Coding, DecodeBudget, NO_KEY_COLUMN, SectionWriter, WHOLE_SECTION_GROUP, zigzag_decode,
    zigzag_encode,
};
use crate::object::tables::TABLE_VERSION;
use crate::object::{
    EncodedSection, MAX_DECOMPRESSED_OBJECT_BYTES, ObjectError, RawSection, SectionKind, TimeUnit,
};

// Metrics columnar codec (sections 60..=64)
// ---------------------------------------------------------------------------

fn encode_metric_series<'a>(
    series: &'a [MetricSeriesRecord],
    strs: &mut StringTableBuilder<'a>,
    key: u64,
    zstd_level: i32,
) -> Result<EncodedSection, ObjectError> {
    let sn = series.len();
    let mut s_ids = Vec::with_capacity(sn);
    let mut s_metrics = Vec::with_capacity(sn);
    let mut s_services = Vec::with_capacity(sn);
    let mut s_envs = Vec::with_capacity(sn);
    let mut s_versions = Vec::with_capacity(sn);
    let mut s_processes = Vec::with_capacity(sn);
    let mut s_containers = Vec::with_capacity(sn);
    let mut s_namespaces = Vec::with_capacity(sn);
    let mut s_kinds = Vec::with_capacity(sn);
    let mut s_units = Vec::with_capacity(sn);
    let mut s_temps = Vec::with_capacity(sn);
    let mut s_monos = Vec::with_capacity(sn);
    let mut s_bounds_blobs = Vec::new();
    let mut s_res_blobs = Vec::new();
    let mut s_attrs_blobs = Vec::new();

    for s in series {
        s_ids.push(s.series);
        s_metrics.push(u64::from(strs.intern(&s.metric)));
        s_services.push(u64::from(strs.intern(&s.service)));
        s_envs.push(u64::from(strs.intern(&s.env)));
        s_versions.push(u64::from(strs.intern(&s.version)));
        s_processes.push(u64::from(strs.intern(&s.process)));
        s_containers.push(u64::from(strs.intern(&s.container)));
        s_namespaces.push(u64::from(strs.intern(&s.namespace)));
        s_kinds.push(u64::from(strs.intern(&s.kind)));
        s_units.push(u64::from(strs.intern(&s.unit)));
        s_temps.push(u64::from(s.temporality));
        s_monos.push(u64::from(s.monotonic));
        write_f64_slice(&s.bounds, &mut s_bounds_blobs);
        write_kv_map(&s.resource, strs, &mut s_res_blobs);
        write_kv_map(&s.attrs, strs, &mut s_attrs_blobs);
    }

    let mut sw = SectionWriter::new(
        SectionKind::MetricSeries,
        TABLE_VERSION,
        TimeUnit::Ms,
        count_u32(sn)?,
        0,
        zstd_level,
    );
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 0, &s_ids, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 1, &s_metrics, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 2, &s_services, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 3, &s_envs, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 4, &s_versions, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 5, &s_processes, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 6, &s_containers, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 7, &s_namespaces, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 8, &s_kinds, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 9, &s_units, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 10, &s_temps, false)?;
    sw.add_u64_smart(WHOLE_SECTION_GROUP, 11, &s_monos, false)?;
    sw.add_column(
        WHOLE_SECTION_GROUP,
        12,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &s_bounds_blobs,
    )?;
    sw.add_column(
        WHOLE_SECTION_GROUP,
        13,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &s_res_blobs,
    )?;
    sw.add_column(
        WHOLE_SECTION_GROUP,
        14,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &s_attrs_blobs,
    )?;
    sw.finish(key)
}

fn encode_metric_points<'a>(
    points: &'a [MetricPointRecord],
    strs: &mut StringTableBuilder<'a>,
    key: u64,
    zstd_level: i32,
) -> Result<EncodedSection, ObjectError> {
    let pn = points.len();
    let mut p_series = Vec::with_capacity(pn);
    let mut p_metrics = Vec::with_capacity(pn);
    let mut p_ts = Vec::with_capacity(pn);
    let mut p_vals = Vec::with_capacity(pn * 8);
    let mut p_incs = Vec::with_capacity(pn * 8);
    for p in points {
        p_series.push(p.series);
        p_metrics.push(u64::from(strs.intern(&p.metric)));
        p_ts.push(p.ts_ms);
        p_vals.extend_from_slice(&p.value.to_le_bytes());
        p_incs.extend_from_slice(&p.increase.to_le_bytes());
    }

    let p_ts_deltas = encode_i64_deltas(&p_ts);
    let mut pw = SectionWriter::new(
        SectionKind::MetricPoints,
        TABLE_VERSION,
        TimeUnit::Ms,
        count_u32(pn)?,
        p_ts.first().copied().unwrap_or(0),
        zstd_level,
    );
    pw.add_u64_smart(WHOLE_SECTION_GROUP, 0, &p_series, false)?;
    pw.add_u64_smart(WHOLE_SECTION_GROUP, 1, &p_metrics, false)?;
    pw.add_u64_smart(WHOLE_SECTION_GROUP, 2, &p_ts_deltas, true)?;
    pw.add_column(
        WHOLE_SECTION_GROUP,
        3,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &p_vals,
    )?;
    pw.add_column(
        WHOLE_SECTION_GROUP,
        4,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &p_incs,
    )?;
    pw.finish(key)
}

fn encode_metric_histograms<'a>(
    histograms: &'a [MetricHistogramRecord],
    strs: &mut StringTableBuilder<'a>,
    key: u64,
    zstd_level: i32,
) -> Result<EncodedSection, ObjectError> {
    let hn = histograms.len();
    let mut h_series = Vec::with_capacity(hn);
    let mut h_metrics = Vec::with_capacity(hn);
    let mut h_ts = Vec::with_capacity(hn);
    let mut h_counts = Vec::with_capacity(hn);
    let mut h_sums = Vec::with_capacity(hn * 8);
    let mut h_scales = Vec::with_capacity(hn);
    let mut h_zeros = Vec::with_capacity(hn);
    let mut h_pos_off = Vec::with_capacity(hn);
    let mut h_neg_off = Vec::with_capacity(hn);
    let mut h_bounds_blob = Vec::new();
    let mut h_pos_blob = Vec::new();
    let mut h_neg_blob = Vec::new();
    for h in histograms {
        h_series.push(h.series);
        h_metrics.push(u64::from(strs.intern(&h.metric)));
        h_ts.push(h.ts_ms);
        h_counts.push(h.count_increase);
        h_sums.extend_from_slice(&h.sum_increase.to_le_bytes());
        h_scales.push(u64::from(h.scale.to_le_bytes()[0]));
        h_zeros.push(h.zero_count_increase);
        h_pos_off.push(zigzag_encode(i64::from(h.positive_offset)));
        h_neg_off.push(zigzag_encode(i64::from(h.negative_offset)));
        write_f64_slice(&h.bounds, &mut h_bounds_blob);
        write_u64_slice(&h.counts_increase, &mut h_pos_blob);
        write_u64_slice(&h.negative_counts_increase, &mut h_neg_blob);
    }

    let h_ts_deltas = encode_i64_deltas(&h_ts);
    let mut hw = SectionWriter::new(
        SectionKind::MetricHistograms,
        TABLE_VERSION,
        TimeUnit::Ms,
        count_u32(hn)?,
        h_ts.first().copied().unwrap_or(0),
        zstd_level,
    );
    hw.add_u64_smart(WHOLE_SECTION_GROUP, 0, &h_series, false)?;
    hw.add_u64_smart(WHOLE_SECTION_GROUP, 1, &h_metrics, false)?;
    hw.add_u64_smart(WHOLE_SECTION_GROUP, 2, &h_ts_deltas, true)?;
    hw.add_u64_smart(WHOLE_SECTION_GROUP, 3, &h_counts, false)?;
    hw.add_column(
        WHOLE_SECTION_GROUP,
        4,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &h_sums,
    )?;
    hw.add_u64_smart(WHOLE_SECTION_GROUP, 5, &h_scales, false)?;
    hw.add_u64_smart(WHOLE_SECTION_GROUP, 6, &h_zeros, false)?;
    hw.add_u64_smart(WHOLE_SECTION_GROUP, 7, &h_pos_off, false)?;
    hw.add_u64_smart(WHOLE_SECTION_GROUP, 8, &h_neg_off, false)?;
    hw.add_column(
        WHOLE_SECTION_GROUP,
        9,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &h_bounds_blob,
    )?;
    hw.add_column(
        WHOLE_SECTION_GROUP,
        10,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &h_pos_blob,
    )?;
    hw.add_column(
        WHOLE_SECTION_GROUP,
        11,
        Coding::Bytes,
        NO_KEY_COLUMN,
        &h_neg_blob,
    )?;
    hw.finish(key)
}

pub fn encode_metrics_sections(
    chunk: &MetricsChunk,
    key: u64,
    zstd_level: i32,
) -> Result<Vec<EncodedSection>, ObjectError> {
    let mut strs = StringTableBuilder::new();
    let series_sec = encode_metric_series(&chunk.series, &mut strs, key, zstd_level)?;
    let points_sec = encode_metric_points(&chunk.points, &mut strs, key, zstd_level)?;
    let hists_sec = encode_metric_histograms(&chunk.histograms, &mut strs, key, zstd_level)?;
    let strs_sec = strs.encode_section(SectionKind::MetricStrings, key, zstd_level)?;
    let meta_sec = encode_meta_section(SectionKind::MetricChunkMeta, &chunk.meta, key, zstd_level)?;
    Ok(vec![strs_sec, series_sec, points_sec, hists_sec, meta_sec])
}

pub fn decode_metrics_sections(sections: &[RawSection<'_>]) -> Result<MetricsChunk, ObjectError> {
    let budget = DecodeBudget::new(MAX_DECOMPRESSED_OBJECT_BYTES);
    decode_metrics_sections_budgeted(sections, &budget)
}

fn decode_metric_series(
    series_sec: &RawSection<'_>,
    strs: &StringTable,
    budget: &DecodeBudget,
) -> Result<Vec<MetricSeriesRecord>, ObjectError> {
    let sr = open_section(series_sec.bytes, SectionKind::MetricSeries, budget)?;
    let sn = sr.rows as usize;
    let mut series = Vec::with_capacity(sn);
    if sn == 0 {
        return Ok(series);
    }

    let page = sr.read_single_page()?;
    let ids = page
        .column(WHOLE_SECTION_GROUP, 0)?
        .decode_u64(sn, Some(budget))?;
    let metrics = page
        .column(WHOLE_SECTION_GROUP, 1)?
        .decode_u32(sn, Some(budget))?;
    let services = page
        .column(WHOLE_SECTION_GROUP, 2)?
        .decode_u32(sn, Some(budget))?;
    let envs = page
        .column(WHOLE_SECTION_GROUP, 3)?
        .decode_u32(sn, Some(budget))?;
    let versions = page
        .column(WHOLE_SECTION_GROUP, 4)?
        .decode_u32(sn, Some(budget))?;
    let processes = page
        .column(WHOLE_SECTION_GROUP, 5)?
        .decode_u32(sn, Some(budget))?;
    let containers = page
        .column(WHOLE_SECTION_GROUP, 6)?
        .decode_u32(sn, Some(budget))?;
    let namespaces = page
        .column(WHOLE_SECTION_GROUP, 7)?
        .decode_u32(sn, Some(budget))?;
    let kinds = page
        .column(WHOLE_SECTION_GROUP, 8)?
        .decode_u32(sn, Some(budget))?;
    let units = page
        .column(WHOLE_SECTION_GROUP, 9)?
        .decode_u32(sn, Some(budget))?;
    let temps = page
        .column(WHOLE_SECTION_GROUP, 10)?
        .decode_u8(sn, Some(budget))?;
    let monos = page
        .column(WHOLE_SECTION_GROUP, 11)?
        .decode_u8(sn, Some(budget))?;
    let mut bounds_cur = page.column(WHOLE_SECTION_GROUP, 12)?.data;
    let mut res_cur = page.column(WHOLE_SECTION_GROUP, 13)?.data;
    let mut attrs_cur = page.column(WHOLE_SECTION_GROUP, 14)?.data;

    budget.take(sn.saturating_mul(size_of::<MetricSeriesRecord>()))?;
    for i in 0..sn {
        series.push(MetricSeriesRecord {
            series: ids[i],
            metric: strs.get(metrics[i])?.to_owned(),
            service: strs.get(services[i])?.to_owned(),
            env: strs.get(envs[i])?.to_owned(),
            version: strs.get(versions[i])?.to_owned(),
            process: strs.get(processes[i])?.to_owned(),
            container: strs.get(containers[i])?.to_owned(),
            namespace: strs.get(namespaces[i])?.to_owned(),
            kind: strs.get(kinds[i])?.to_owned(),
            unit: strs.get(units[i])?.to_owned(),
            temporality: temps[i],
            monotonic: monos[i] != 0,
            bounds: read_f64_slice(&mut bounds_cur, budget)?,
            resource: read_kv_map(&mut res_cur, strs, budget)?,
            attrs: read_kv_map(&mut attrs_cur, strs, budget)?,
        });
    }
    Ok(series)
}

fn decode_metric_points(
    points_sec: &RawSection<'_>,
    strs: &StringTable,
    budget: &DecodeBudget,
) -> Result<Vec<MetricPointRecord>, ObjectError> {
    let pr = open_section(points_sec.bytes, SectionKind::MetricPoints, budget)?;
    let pn = pr.rows as usize;
    let mut points = Vec::with_capacity(pn);
    if pn == 0 {
        return Ok(points);
    }

    let page = pr.read_single_page()?;
    let p_series = page
        .column(WHOLE_SECTION_GROUP, 0)?
        .decode_u64(pn, Some(budget))?;
    let p_metrics = page
        .column(WHOLE_SECTION_GROUP, 1)?
        .decode_u32(pn, Some(budget))?;
    let ts_deltas = page
        .column(WHOLE_SECTION_GROUP, 2)?
        .decode_u64(pn, Some(budget))?;
    let val_bytes = page.column(WHOLE_SECTION_GROUP, 3)?.data;
    let inc_bytes = page.column(WHOLE_SECTION_GROUP, 4)?.data;
    if val_bytes.len() != pn.saturating_mul(8) || inc_bytes.len() != pn.saturating_mul(8) {
        return Err(ObjectError::Layout(
            "metric point f64 column length mismatch".into(),
        ));
    }
    let ts_vals = decode_i64_deltas(&ts_deltas);
    budget.take(pn.saturating_mul(size_of::<MetricPointRecord>()))?;
    for i in 0..pn {
        let mut vb = [0_u8; 8];
        vb.copy_from_slice(&val_bytes[i * 8..(i + 1) * 8]);
        let mut ib = [0_u8; 8];
        ib.copy_from_slice(&inc_bytes[i * 8..(i + 1) * 8]);
        points.push(MetricPointRecord {
            series: p_series[i],
            metric: strs.get(p_metrics[i])?.to_owned(),
            ts_ms: ts_vals[i],
            value: f64::from_le_bytes(vb),
            increase: f64::from_le_bytes(ib),
        });
    }
    Ok(points)
}

fn decode_metric_histograms(
    hists_sec: &RawSection<'_>,
    strs: &StringTable,
    budget: &DecodeBudget,
) -> Result<Vec<MetricHistogramRecord>, ObjectError> {
    let hr = open_section(hists_sec.bytes, SectionKind::MetricHistograms, budget)?;
    let hn = hr.rows as usize;
    let mut histograms = Vec::with_capacity(hn);
    if hn == 0 {
        return Ok(histograms);
    }

    let page = hr.read_single_page()?;
    let h_series = page
        .column(WHOLE_SECTION_GROUP, 0)?
        .decode_u64(hn, Some(budget))?;
    let h_metrics = page
        .column(WHOLE_SECTION_GROUP, 1)?
        .decode_u32(hn, Some(budget))?;
    let ts_deltas = page
        .column(WHOLE_SECTION_GROUP, 2)?
        .decode_u64(hn, Some(budget))?;
    let counts = page
        .column(WHOLE_SECTION_GROUP, 3)?
        .decode_u64(hn, Some(budget))?;
    let sum_bytes = page.column(WHOLE_SECTION_GROUP, 4)?.data;
    if sum_bytes.len() != hn.saturating_mul(8) {
        return Err(ObjectError::Layout(
            "histogram sum column length mismatch".into(),
        ));
    }
    let scales = page
        .column(WHOLE_SECTION_GROUP, 5)?
        .decode_u8(hn, Some(budget))?;
    let zeros = page
        .column(WHOLE_SECTION_GROUP, 6)?
        .decode_u64(hn, Some(budget))?;
    let pos_offs = page
        .column(WHOLE_SECTION_GROUP, 7)?
        .decode_u64(hn, Some(budget))?;
    let neg_offs = page
        .column(WHOLE_SECTION_GROUP, 8)?
        .decode_u64(hn, Some(budget))?;
    let mut bounds_cur = page.column(WHOLE_SECTION_GROUP, 9)?.data;
    let mut pos_cur = page.column(WHOLE_SECTION_GROUP, 10)?.data;
    let mut neg_cur = page.column(WHOLE_SECTION_GROUP, 11)?.data;

    let ts_vals = decode_i64_deltas(&ts_deltas);
    budget.take(hn.saturating_mul(size_of::<MetricHistogramRecord>()))?;
    for i in 0..hn {
        let mut sb = [0_u8; 8];
        sb.copy_from_slice(&sum_bytes[i * 8..(i + 1) * 8]);
        let po = i32::try_from(zigzag_decode(pos_offs[i]))
            .map_err(|_| ObjectError::Layout("histogram positive_offset out of i32".into()))?;
        let no = i32::try_from(zigzag_decode(neg_offs[i]))
            .map_err(|_| ObjectError::Layout("histogram negative_offset out of i32".into()))?;
        histograms.push(MetricHistogramRecord {
            series: h_series[i],
            metric: strs.get(h_metrics[i])?.to_owned(),
            ts_ms: ts_vals[i],
            count_increase: counts[i],
            sum_increase: f64::from_le_bytes(sb),
            scale: i8::from_le_bytes([scales[i]]),
            bounds: read_f64_slice(&mut bounds_cur, budget)?,
            counts_increase: read_u64_slice(&mut pos_cur, budget)?,
            zero_count_increase: zeros[i],
            positive_offset: po,
            negative_offset: no,
            negative_counts_increase: read_u64_slice(&mut neg_cur, budget)?,
        });
    }
    Ok(histograms)
}

pub fn decode_metrics_sections_budgeted(
    sections: &[RawSection<'_>],
    budget: &DecodeBudget,
) -> Result<MetricsChunk, ObjectError> {
    let str_sec = find_section(sections, SectionKind::MetricStrings)?;
    let series_sec = find_section(sections, SectionKind::MetricSeries)?;
    let points_sec = find_section(sections, SectionKind::MetricPoints)?;
    let hists_sec = find_section(sections, SectionKind::MetricHistograms)?;
    let meta_sec = find_section(sections, SectionKind::MetricChunkMeta)?;

    let strs = StringTable::decode_section(str_sec, SectionKind::MetricStrings, budget)?;
    let meta = decode_meta_section(meta_sec, SectionKind::MetricChunkMeta, budget)?;
    let series = decode_metric_series(series_sec, &strs, budget)?;
    let points = decode_metric_points(points_sec, &strs, budget)?;
    let histograms = decode_metric_histograms(hists_sec, &strs, budget)?;

    Ok(MetricsChunk {
        meta,
        series,
        points,
        histograms,
    })
}
