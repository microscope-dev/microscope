//! OTLP protobuf decoding and conversion into normalized `TelemetryEvent`s.

use std::collections::BTreeMap;

use opentelemetry_proto::tonic::{
    collector::{
        logs::v1::ExportLogsServiceRequest, metrics::v1::ExportMetricsServiceRequest,
        trace::v1::ExportTraceServiceRequest,
    },
    common::v1::{AnyValue, KeyValue, any_value},
    metrics::v1::{
        ExponentialHistogram, Gauge, Histogram, Sum, Summary, metric, number_data_point,
    },
    resource::v1::Resource,
};
use prost::Message as _;

use crate::{
    Result,
    normalizer::{
        MetricKindTag, RawHistogram, RawLog, RawMetric, RawSenderContext, RawSpan, RawSpanEvent,
        RawSpanLink, TelemetryEvent, unix_now_ns,
    },
};

#[must_use]
pub fn convert_otlp_logs(req: ExportLogsServiceRequest) -> Vec<TelemetryEvent> {
    let mut out = Vec::new();
    let now = unix_now_ns();
    for rl in req.resource_logs {
        let res_ctx = convert_resource(rl.resource.as_ref());
        for sl in rl.scope_logs {
            let scope = sl.scope.map(|s| s.name).unwrap_or_default();
            for rec in sl.log_records {
                let ts_ns = i64::try_from(rec.time_unix_nano).unwrap_or(0);
                let obs_ns = i64::try_from(rec.observed_time_unix_nano).unwrap_or(now);
                let effective_ts = if ts_ns != 0 { ts_ns } else { obs_ns };
                let severity = u8::try_from(rec.severity_number.clamp(0, 24)).unwrap_or(0);
                let body = rec.body.as_ref().map(any_value_to_str).unwrap_or_default();
                let trace_id = bytes_to_trace_id(&rec.trace_id);
                let span_id = bytes_to_span_id(&rec.span_id);
                let attrs = convert_kvs(&rec.attributes);
                let event = if rec.event_name.is_empty() {
                    attrs.get("event.name").cloned().unwrap_or_default()
                } else {
                    rec.event_name
                };
                out.push(TelemetryEvent::Log(RawLog {
                    ts_ns: effective_ts,
                    observed_ts_ns: obs_ns,
                    trace_id,
                    span_id,
                    severity,
                    severity_text: rec.severity_text,
                    event,
                    body,
                    scope: scope.clone(),
                    attrs,
                    sender: res_ctx.clone(),
                }));
            }
        }
    }
    out
}

#[must_use]
pub fn convert_otlp_traces(req: ExportTraceServiceRequest) -> Vec<TelemetryEvent> {
    let mut out = Vec::new();
    for rs in req.resource_spans {
        let res_ctx = convert_resource(rs.resource.as_ref());
        for ss in rs.scope_spans {
            let scope = ss.scope.map(|s| s.name).unwrap_or_default();
            for sp in ss.spans {
                let start_ns = i64::try_from(sp.start_time_unix_nano).unwrap_or(0);
                let end_ns = i64::try_from(sp.end_time_unix_nano).unwrap_or(start_ns);
                let duration_ns = end_ns.saturating_sub(start_ns).max(0).cast_unsigned();
                let kind = u8::try_from(sp.kind.clamp(0, 5)).unwrap_or(0);
                let (status, status_message) = sp.status.map_or((0, String::new()), |s| {
                    (u8::try_from(s.code.clamp(0, 2)).unwrap_or(0), s.message)
                });
                let events = sp
                    .events
                    .into_iter()
                    .map(|ev| RawSpanEvent {
                        ts_ns: i64::try_from(ev.time_unix_nano).unwrap_or(start_ns),
                        name: ev.name,
                        attrs: convert_kvs(&ev.attributes),
                    })
                    .collect();
                let links = sp
                    .links
                    .into_iter()
                    .map(|lk| RawSpanLink {
                        trace_id: bytes_to_trace_id(&lk.trace_id),
                        span_id: bytes_to_span_id(&lk.span_id),
                        attrs: convert_kvs(&lk.attributes),
                    })
                    .collect();

                out.push(TelemetryEvent::Span(RawSpan {
                    ts_ns: start_ns,
                    duration_ns,
                    trace_id: bytes_to_trace_id(&sp.trace_id),
                    span_id: bytes_to_span_id(&sp.span_id),
                    parent_span_id: bytes_to_span_id(&sp.parent_span_id),
                    name: sp.name,
                    kind,
                    status,
                    status_message,
                    scope: scope.clone(),
                    attrs: convert_kvs(&sp.attributes),
                    events,
                    links,
                    sender: res_ctx.clone(),
                }));
            }
        }
    }
    out
}

#[must_use]
pub fn convert_otlp_metrics(req: ExportMetricsServiceRequest) -> Vec<TelemetryEvent> {
    let mut out = Vec::new();
    let now = unix_now_ns();
    for rm in req.resource_metrics {
        let res_ctx = convert_resource(rm.resource.as_ref());
        for sm in rm.scope_metrics {
            for m in sm.metrics {
                if m.name.is_empty() {
                    continue;
                }
                let Some(data) = m.data else { continue };
                match data {
                    metric::Data::Gauge(g) => {
                        convert_gauge(&m.name, &m.unit, g, now, &res_ctx, &mut out);
                    }
                    metric::Data::Sum(s) => {
                        convert_sum(&m.name, &m.unit, s, now, &res_ctx, &mut out);
                    }
                    metric::Data::Histogram(h) => {
                        convert_histogram(&m.name, &m.unit, h, now, &res_ctx, &mut out);
                    }
                    metric::Data::ExponentialHistogram(eh) => {
                        convert_exp_histogram(&m.name, &m.unit, eh, now, &res_ctx, &mut out);
                    }
                    metric::Data::Summary(sum) => {
                        convert_summary(&m.name, &m.unit, sum, now, &res_ctx, &mut out);
                    }
                }
            }
        }
    }
    out
}

fn convert_gauge(
    name: &str,
    unit: &str,
    g: Gauge,
    now: i64,
    res_ctx: &RawSenderContext,
    out: &mut Vec<TelemetryEvent>,
) {
    for dp in g.data_points {
        let ts_ns = i64::try_from(dp.time_unix_nano).unwrap_or(now);
        let start_ts_ns = i64::try_from(dp.start_time_unix_nano).unwrap_or(0);
        out.push(TelemetryEvent::Metric(RawMetric {
            ts_ns,
            start_ts_ns,
            name: name.to_owned(),
            kind: MetricKindTag::Gauge,
            unit: unit.to_owned(),
            is_delta: false,
            monotonic: false,
            value: dp_value(dp.value),
            labels: convert_kvs(&dp.attributes),
            sender: res_ctx.clone(),
        }));
    }
}

fn convert_sum(
    name: &str,
    unit: &str,
    s: Sum,
    now: i64,
    res_ctx: &RawSenderContext,
    out: &mut Vec<TelemetryEvent>,
) {
    let is_delta = s.aggregation_temporality == 1;
    let kind = if s.is_monotonic {
        MetricKindTag::Counter
    } else {
        MetricKindTag::UpDownCounter
    };
    for dp in s.data_points {
        let ts_ns = i64::try_from(dp.time_unix_nano).unwrap_or(now);
        let start_ts_ns = i64::try_from(dp.start_time_unix_nano).unwrap_or(0);
        out.push(TelemetryEvent::Metric(RawMetric {
            ts_ns,
            start_ts_ns,
            name: name.to_owned(),
            kind,
            unit: unit.to_owned(),
            is_delta,
            monotonic: s.is_monotonic,
            value: dp_value(dp.value),
            labels: convert_kvs(&dp.attributes),
            sender: res_ctx.clone(),
        }));
    }
}

fn convert_histogram(
    name: &str,
    unit: &str,
    h: Histogram,
    now: i64,
    res_ctx: &RawSenderContext,
    out: &mut Vec<TelemetryEvent>,
) {
    let is_delta = h.aggregation_temporality == 1;
    for dp in h.data_points {
        let ts_ns = i64::try_from(dp.time_unix_nano).unwrap_or(now);
        let start_ts_ns = i64::try_from(dp.start_time_unix_nano).unwrap_or(0);
        out.push(TelemetryEvent::Histogram(RawHistogram {
            ts_ns,
            start_ts_ns,
            name: name.to_owned(),
            unit: unit.to_owned(),
            is_delta,
            count: dp.count,
            sum: dp.sum.unwrap_or(0.0),
            scale: i8::MIN,
            bounds: dp.explicit_bounds,
            counts: dp.bucket_counts,
            zero_count: 0,
            positive_offset: 0,
            negative_offset: 0,
            negative_counts: Vec::new(),
            labels: convert_kvs(&dp.attributes),
            sender: res_ctx.clone(),
        }));
    }
}

fn convert_exp_histogram(
    name: &str,
    unit: &str,
    eh: ExponentialHistogram,
    now: i64,
    res_ctx: &RawSenderContext,
    out: &mut Vec<TelemetryEvent>,
) {
    let is_delta = eh.aggregation_temporality == 1;
    for dp in eh.data_points {
        let ts_ns = i64::try_from(dp.time_unix_nano).unwrap_or(now);
        let start_ts_ns = i64::try_from(dp.start_time_unix_nano).unwrap_or(0);
        let scale =
            i8::try_from(dp.scale.clamp(i32::from(i8::MIN + 1), i32::from(i8::MAX))).unwrap_or(0);
        let (pos_off, pos_counts) = dp
            .positive
            .map_or((0, Vec::new()), |b| (b.offset, b.bucket_counts));
        let (neg_off, neg_counts) = dp
            .negative
            .map_or((0, Vec::new()), |b| (b.offset, b.bucket_counts));
        out.push(TelemetryEvent::Histogram(RawHistogram {
            ts_ns,
            start_ts_ns,
            name: name.to_owned(),
            unit: unit.to_owned(),
            is_delta,
            count: dp.count,
            sum: dp.sum.unwrap_or(0.0),
            scale,
            bounds: Vec::new(),
            counts: pos_counts,
            zero_count: dp.zero_count,
            positive_offset: pos_off,
            negative_offset: neg_off,
            negative_counts: neg_counts,
            labels: convert_kvs(&dp.attributes),
            sender: res_ctx.clone(),
        }));
    }
}

fn convert_summary(
    name: &str,
    unit: &str,
    sum: Summary,
    now: i64,
    res_ctx: &RawSenderContext,
    out: &mut Vec<TelemetryEvent>,
) {
    for dp in sum.data_points {
        let ts_ns = i64::try_from(dp.time_unix_nano).unwrap_or(now);
        let start_ts_ns = i64::try_from(dp.start_time_unix_nano).unwrap_or(0);
        let labels = convert_kvs(&dp.attributes);
        out.push(TelemetryEvent::Metric(RawMetric {
            ts_ns,
            start_ts_ns,
            name: format!("{name}_sum"),
            kind: MetricKindTag::Counter,
            unit: unit.to_owned(),
            is_delta: false,
            monotonic: true,
            value: dp.sum,
            labels: labels.clone(),
            sender: res_ctx.clone(),
        }));
        #[expect(
            clippy::cast_precision_loss,
            reason = "OTLP summary observation count maps to f64 metric point value"
        )]
        let count_val = dp.count as f64;
        out.push(TelemetryEvent::Metric(RawMetric {
            ts_ns,
            start_ts_ns,
            name: format!("{name}_count"),
            kind: MetricKindTag::Counter,
            unit: String::new(),
            is_delta: false,
            monotonic: true,
            value: count_val,
            labels,
            sender: res_ctx.clone(),
        }));
    }
}

pub fn decode_otlp_logs_proto(bytes: &[u8]) -> Result<Vec<TelemetryEvent>> {
    let req = ExportLogsServiceRequest::decode(bytes)?;
    Ok(convert_otlp_logs(req))
}

pub fn decode_otlp_traces_proto(bytes: &[u8]) -> Result<Vec<TelemetryEvent>> {
    let req = ExportTraceServiceRequest::decode(bytes)?;
    Ok(convert_otlp_traces(req))
}

pub fn decode_otlp_metrics_proto(bytes: &[u8]) -> Result<Vec<TelemetryEvent>> {
    let req = ExportMetricsServiceRequest::decode(bytes)?;
    Ok(convert_otlp_metrics(req))
}

fn convert_resource(res: Option<&Resource>) -> RawSenderContext {
    let attrs = res.map_or_else(BTreeMap::new, |r| convert_kvs(&r.attributes));
    RawSenderContext::from_otlp_resource(attrs)
}

fn convert_kvs(kvs: &[KeyValue]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for kv in kvs {
        if !kv.key.is_empty() {
            let val = kv.value.as_ref().map(any_value_to_str).unwrap_or_default();
            map.insert(kv.key.clone(), val);
        }
    }
    map
}

fn any_value_to_str(v: &AnyValue) -> String {
    match v.value.as_ref() {
        Some(any_value::Value::StringValue(s)) => s.clone(),
        Some(any_value::Value::BoolValue(b)) => if *b { "true" } else { "false" }.to_owned(),
        Some(any_value::Value::IntValue(i)) => i.to_string(),
        Some(any_value::Value::DoubleValue(d)) => d.to_string(),
        Some(any_value::Value::BytesValue(b)) => {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.encode(b)
        }
        Some(any_value::Value::ArrayValue(arr)) => {
            let items: Vec<String> = arr.values.iter().map(any_value_to_str).collect();
            serde_json::to_string(&items).unwrap_or_default()
        }
        Some(any_value::Value::KvlistValue(kv)) => {
            let map = convert_kvs(&kv.values);
            serde_json::to_string(&map).unwrap_or_default()
        }
        Some(any_value::Value::StringValueStrindex(idx)) => idx.to_string(),
        None => String::new(),
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "OTLP int64 metric samples are represented as f64 in RawMetric"
)]
const fn dp_value(v: Option<number_data_point::Value>) -> f64 {
    match v {
        Some(number_data_point::Value::AsDouble(d)) => d,
        Some(number_data_point::Value::AsInt(i)) => i as f64,
        None => 0.0,
    }
}

const fn bytes_to_trace_id(b: &[u8]) -> [u8; 16] {
    let mut out = [0_u8; 16];
    if b.len() == 16 {
        let mut i = 0;
        while i < 16 {
            out[i] = b[i];
            i += 1;
        }
    }
    out
}

const fn bytes_to_span_id(b: &[u8]) -> u64 {
    if b.len() == 8 {
        u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    } else {
        0
    }
}
