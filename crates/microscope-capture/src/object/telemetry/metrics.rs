use super::{
    MetricHistogramRecord, MetricPointRecord, MetricSeriesRecord, MetricsChunk, StringTable,
    StringTableBuilder, decode_meta_section, encode_meta_section, find_section,
};
use crate::object::codec::DecodeBudget;
use crate::object::columnar::define_columnar_codec;
use crate::object::{
    EncodedSection, MAX_DECOMPRESSED_OBJECT_BYTES, ObjectError, RawSection, SectionKind, TimeUnit,
};

// Metrics columnar codec (sections 60..=64)
// ---------------------------------------------------------------------------

define_columnar_codec! {
    telemetry encode_metric_series / decode_metric_series {
        section: SectionKind::MetricSeries,
        time_unit: TimeUnit::Ms,
        record: MetricSeriesRecord,
        columns: [
            0 => series: u64,
            1 => metric: str,
            2 => service: str,
            3 => env: str,
            4 => version: str,
            5 => process: str,
            6 => container: str,
            7 => namespace: str,
            8 => kind: str,
            9 => unit: str,
            10 => temporality: u8,
            11 => monotonic: bool,
            12 => bounds: f64_slice,
            13 => resource: kv_map,
            14 => attrs: kv_map,
        ]
    }
}

define_columnar_codec! {
    telemetry encode_metric_points / decode_metric_points {
        section: SectionKind::MetricPoints,
        time_unit: TimeUnit::Ms,
        record: MetricPointRecord,
        base_ts: ts_ms,
        columns: [
            0 => series: u64,
            1 => metric: str,
            2 => ts_ms: i64_delta,
            3 => value: f64,
            4 => increase: f64,
        ]
    }
}

define_columnar_codec! {
    telemetry encode_metric_histograms / decode_metric_histograms {
        section: SectionKind::MetricHistograms,
        time_unit: TimeUnit::Ms,
        record: MetricHistogramRecord,
        base_ts: ts_ms,
        columns: [
            0 => series: u64,
            1 => metric: str,
            2 => ts_ms: i64_delta,
            3 => count_increase: u64,
            4 => sum_increase: f64,
            5 => scale: i8,
            6 => zero_count_increase: u64,
            7 => positive_offset: i32_zz,
            8 => negative_offset: i32_zz,
            9 => bounds: f64_slice,
            10 => counts_increase: u64_slice,
            11 => negative_counts_increase: u64_slice,
        ]
    }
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
