//! Explicit OTLP/HTTP JSON decoders implementing the OpenTelemetry JSON
//! protobuf mapping: lowercase-hex `traceId`/`spanId` and string-or-number
//! 64-bit integers.

use std::collections::BTreeMap;

use serde_json::Value;

use super::normalizer::{
    MetricKindTag, RawHistogram, RawLog, RawMetric, RawSenderContext, RawSpan, RawSpanEvent,
    RawSpanLink, TelemetryEvent, unix_now_ns,
};

/// Decodes OTLP JSON `ExportLogsServiceRequest` into `TelemetryEvent`s.
pub fn decode_otlp_logs_json(bytes: &[u8]) -> anyhow::Result<Vec<TelemetryEvent>> {
    let root: Value = serde_json::from_slice(bytes)?;
    let mut out = Vec::new();
    let now = unix_now_ns();
    for rl in arr_field(&root, "resourceLogs", "resource_logs") {
        let res_ctx = parse_resource_json(rl.get("resource"));
        for sl in arr_field(rl, "scopeLogs", "scope_logs") {
            let scope = sl
                .get("scope")
                .and_then(|s| s.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            for rec in arr_field(sl, "logRecords", "log_records") {
                let ts_ns = i64_field(rec, "timeUnixNano", "time_unix_nano").unwrap_or(0);
                let obs_ns = i64_field(rec, "observedTimeUnixNano", "observed_time_unix_nano")
                    .unwrap_or(now);
                let effective_ts = if ts_ns != 0 { ts_ns } else { obs_ns };
                let severity = parse_severity_json(rec);
                let severity_text = str_field(rec, "severityText", "severity_text")
                    .unwrap_or("")
                    .to_owned();
                let body = rec.get("body").map(any_value_to_string).unwrap_or_default();
                let trace_id = str_field(rec, "traceId", "trace_id")
                    .and_then(parse_hex_16)
                    .unwrap_or([0; 16]);
                let span_id = str_field(rec, "spanId", "span_id")
                    .and_then(parse_hex_u64)
                    .unwrap_or(0);
                let attrs = parse_kv_list_json(rec.get("attributes"));
                let event = str_field(rec, "eventName", "event_name")
                    .map(str::to_owned)
                    .or_else(|| attrs.get("event.name").cloned())
                    .unwrap_or_default();
                out.push(TelemetryEvent::Log(RawLog {
                    ts_ns: effective_ts,
                    observed_ts_ns: obs_ns,
                    trace_id,
                    span_id,
                    severity,
                    severity_text,
                    event,
                    body,
                    scope: scope.clone(),
                    attrs,
                    sender: res_ctx.clone(),
                }));
            }
        }
    }
    Ok(out)
}

/// Decodes OTLP JSON `ExportTraceServiceRequest` into `TelemetryEvent`s.
pub fn decode_otlp_traces_json(bytes: &[u8]) -> anyhow::Result<Vec<TelemetryEvent>> {
    let root: Value = serde_json::from_slice(bytes)?;
    let mut out = Vec::new();
    for rs in arr_field(&root, "resourceSpans", "resource_spans") {
        let res_ctx = parse_resource_json(rs.get("resource"));
        for ss in arr_field(rs, "scopeSpans", "scope_spans") {
            let scope = ss
                .get("scope")
                .and_then(|s| s.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            for sp in arr_field(ss, "spans", "spans") {
                let start_ns =
                    i64_field(sp, "startTimeUnixNano", "start_time_unix_nano").unwrap_or(0);
                let end_ns =
                    i64_field(sp, "endTimeUnixNano", "end_time_unix_nano").unwrap_or(start_ns);
                let duration_ns = end_ns.saturating_sub(start_ns).max(0).cast_unsigned();
                let trace_id = str_field(sp, "traceId", "trace_id")
                    .and_then(parse_hex_16)
                    .unwrap_or([0; 16]);
                let span_id = str_field(sp, "spanId", "span_id")
                    .and_then(parse_hex_u64)
                    .unwrap_or(0);
                let parent_span_id = str_field(sp, "parentSpanId", "parent_span_id")
                    .and_then(parse_hex_u64)
                    .unwrap_or(0);
                let name = sp
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let kind = parse_span_kind_json(sp.get("kind"));
                let (status, status_message) = parse_status_json(sp.get("status"));
                let attrs = parse_kv_list_json(sp.get("attributes"));

                let mut events = Vec::new();
                for ev in arr_field(sp, "events", "events") {
                    events.push(RawSpanEvent {
                        ts_ns: i64_field(ev, "timeUnixNano", "time_unix_nano").unwrap_or(start_ns),
                        name: ev
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        attrs: parse_kv_list_json(ev.get("attributes")),
                    });
                }
                let mut links = Vec::new();
                for lk in arr_field(sp, "links", "links") {
                    links.push(RawSpanLink {
                        trace_id: str_field(lk, "traceId", "trace_id")
                            .and_then(parse_hex_16)
                            .unwrap_or([0; 16]),
                        span_id: str_field(lk, "spanId", "span_id")
                            .and_then(parse_hex_u64)
                            .unwrap_or(0),
                        attrs: parse_kv_list_json(lk.get("attributes")),
                    });
                }

                out.push(TelemetryEvent::Span(RawSpan {
                    ts_ns: start_ns,
                    duration_ns,
                    trace_id,
                    span_id,
                    parent_span_id,
                    name,
                    kind,
                    status,
                    status_message,
                    scope: scope.clone(),
                    attrs,
                    events,
                    links,
                    sender: res_ctx.clone(),
                }));
            }
        }
    }
    Ok(out)
}

/// Decodes OTLP JSON `ExportMetricsServiceRequest` into `TelemetryEvent`s.
#[allow(clippy::too_many_lines)]
pub fn decode_otlp_metrics_json(bytes: &[u8]) -> anyhow::Result<Vec<TelemetryEvent>> {
    let root: Value = serde_json::from_slice(bytes)?;
    let mut out = Vec::new();
    let now = unix_now_ns();
    for rm in arr_field(&root, "resourceMetrics", "resource_metrics") {
        let res_ctx = parse_resource_json(rm.get("resource"));
        for sm in arr_field(rm, "scopeMetrics", "scope_metrics") {
            for m in arr_field(sm, "metrics", "metrics") {
                let name = m
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if name.is_empty() {
                    continue;
                }
                let unit = m
                    .get("unit")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();

                if let Some(g) = m.get("gauge") {
                    for dp in arr_field(g, "dataPoints", "data_points") {
                        let ts_ns = i64_field(dp, "timeUnixNano", "time_unix_nano").unwrap_or(now);
                        let value = number_dp_value_json(dp);
                        out.push(TelemetryEvent::Metric(RawMetric {
                            ts_ns,
                            start_ts_ns: i64_field(dp, "startTimeUnixNano", "start_time_unix_nano")
                                .unwrap_or(0),
                            name: name.clone(),
                            kind: MetricKindTag::Gauge,
                            unit: unit.clone(),
                            is_delta: false,
                            monotonic: false,
                            value,
                            labels: parse_kv_list_json(dp.get("attributes")),
                            sender: res_ctx.clone(),
                        }));
                    }
                } else if let Some(s) = m.get("sum") {
                    let is_delta = parse_temporality_json(
                        s.get("aggregationTemporality")
                            .or_else(|| s.get("aggregation_temporality")),
                    );
                    let monotonic = s
                        .get("isMonotonic")
                        .or_else(|| s.get("is_monotonic"))
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let kind = if monotonic {
                        MetricKindTag::Counter
                    } else {
                        MetricKindTag::UpDownCounter
                    };
                    for dp in arr_field(s, "dataPoints", "data_points") {
                        let ts_ns = i64_field(dp, "timeUnixNano", "time_unix_nano").unwrap_or(now);
                        let value = number_dp_value_json(dp);
                        out.push(TelemetryEvent::Metric(RawMetric {
                            ts_ns,
                            start_ts_ns: i64_field(dp, "startTimeUnixNano", "start_time_unix_nano")
                                .unwrap_or(0),
                            name: name.clone(),
                            kind,
                            unit: unit.clone(),
                            is_delta,
                            monotonic,
                            value,
                            labels: parse_kv_list_json(dp.get("attributes")),
                            sender: res_ctx.clone(),
                        }));
                    }
                } else if let Some(h) = m.get("histogram") {
                    let is_delta = parse_temporality_json(
                        h.get("aggregationTemporality")
                            .or_else(|| h.get("aggregation_temporality")),
                    );
                    for dp in arr_field(h, "dataPoints", "data_points") {
                        let ts_ns = i64_field(dp, "timeUnixNano", "time_unix_nano").unwrap_or(now);
                        let start_ts_ns =
                            i64_field(dp, "startTimeUnixNano", "start_time_unix_nano").unwrap_or(0);
                        let count = u64_field(dp, "count", "count").unwrap_or(0);
                        let sum = dp.get("sum").and_then(value_to_f64).unwrap_or(0.0);
                        let bounds: Vec<f64> = arr_field(dp, "explicitBounds", "explicit_bounds")
                            .iter()
                            .filter_map(value_to_f64)
                            .collect();
                        let counts: Vec<u64> = arr_field(dp, "bucketCounts", "bucket_counts")
                            .iter()
                            .filter_map(value_to_u64)
                            .collect();
                        out.push(TelemetryEvent::Histogram(RawHistogram {
                            ts_ns,
                            start_ts_ns,
                            name: name.clone(),
                            unit: unit.clone(),
                            is_delta,
                            count,
                            sum,
                            scale: i8::MIN,
                            bounds,
                            counts,
                            zero_count: 0,
                            positive_offset: 0,
                            negative_offset: 0,
                            negative_counts: Vec::new(),
                            labels: parse_kv_list_json(dp.get("attributes")),
                            sender: res_ctx.clone(),
                        }));
                    }
                } else if let Some(eh) = m
                    .get("exponentialHistogram")
                    .or_else(|| m.get("exponential_histogram"))
                {
                    let is_delta = parse_temporality_json(
                        eh.get("aggregationTemporality")
                            .or_else(|| eh.get("aggregation_temporality")),
                    );
                    for dp in arr_field(eh, "dataPoints", "data_points") {
                        let ts_ns = i64_field(dp, "timeUnixNano", "time_unix_nano").unwrap_or(now);
                        let start_ts_ns =
                            i64_field(dp, "startTimeUnixNano", "start_time_unix_nano").unwrap_or(0);
                        let count = u64_field(dp, "count", "count").unwrap_or(0);
                        let sum = dp.get("sum").and_then(value_to_f64).unwrap_or(0.0);
                        let scale = dp
                            .get("scale")
                            .and_then(value_to_i64)
                            .and_then(|v| i8::try_from(v).ok())
                            .unwrap_or(0);
                        let zero_count = u64_field(dp, "zeroCount", "zero_count").unwrap_or(0);
                        let (pos_off, pos_counts) = parse_exp_buckets_json(dp.get("positive"));
                        let (neg_off, neg_counts) = parse_exp_buckets_json(dp.get("negative"));
                        out.push(TelemetryEvent::Histogram(RawHistogram {
                            ts_ns,
                            start_ts_ns,
                            name: name.clone(),
                            unit: unit.clone(),
                            is_delta,
                            count,
                            sum,
                            scale,
                            bounds: Vec::new(),
                            counts: pos_counts,
                            zero_count,
                            positive_offset: pos_off,
                            negative_offset: neg_off,
                            negative_counts: neg_counts,
                            labels: parse_kv_list_json(dp.get("attributes")),
                            sender: res_ctx.clone(),
                        }));
                    }
                }
            }
        }
    }
    Ok(out)
}

fn parse_exp_buckets_json(v: Option<&Value>) -> (i32, Vec<u64>) {
    let Some(obj) = v else {
        return (0, Vec::new());
    };
    let offset = obj
        .get("offset")
        .and_then(value_to_i64)
        .and_then(|x| i32::try_from(x).ok())
        .unwrap_or(0);
    let counts = arr_field(obj, "bucketCounts", "bucket_counts")
        .iter()
        .filter_map(value_to_u64)
        .collect();
    (offset, counts)
}

fn parse_resource_json(res: Option<&Value>) -> RawSenderContext {
    let attrs = parse_kv_list_json(res.and_then(|r| r.get("attributes")));
    RawSenderContext::from_otlp_resource(attrs)
}

fn parse_kv_list_json(v: Option<&Value>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Some(arr) = v.and_then(Value::as_array) else {
        return map;
    };
    for item in arr {
        let Some(k) = item.get("key").and_then(Value::as_str) else {
            continue;
        };
        if k.is_empty() {
            continue;
        }
        let val = item
            .get("value")
            .map(any_value_to_string)
            .unwrap_or_default();
        map.insert(k.to_owned(), val);
    }
    map
}

fn any_value_to_string(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        return s.to_owned();
    }
    if let Some(s) = str_field(v, "stringValue", "string_value") {
        return s.to_owned();
    }
    if let Some(b) = v
        .get("boolValue")
        .or_else(|| v.get("bool_value"))
        .and_then(Value::as_bool)
    {
        return if b { "true" } else { "false" }.to_owned();
    }
    if let Some(i) = i64_field(v, "intValue", "int_value") {
        return i.to_string();
    }
    if let Some(d) = v
        .get("doubleValue")
        .or_else(|| v.get("double_value"))
        .and_then(value_to_f64)
    {
        return d.to_string();
    }
    if let Some(b64) = str_field(v, "bytesValue", "bytes_value") {
        return b64.to_owned();
    }
    if let Some(arr) = v.get("arrayValue").or_else(|| v.get("array_value")) {
        let vals: Vec<String> = arr_field(arr, "values", "values")
            .iter()
            .map(any_value_to_string)
            .collect();
        return serde_json::to_string(&vals).unwrap_or_default();
    }
    if let Some(kv) = v.get("kvlistValue").or_else(|| v.get("kvlist_value")) {
        let map = parse_kv_list_json(kv.get("values"));
        return serde_json::to_string(&map).unwrap_or_default();
    }
    String::new()
}

#[allow(clippy::cast_precision_loss)]
fn number_dp_value_json(dp: &Value) -> f64 {
    if let Some(d) = dp
        .get("asDouble")
        .or_else(|| dp.get("as_double"))
        .and_then(value_to_f64)
    {
        return d;
    }
    if let Some(i) = i64_field(dp, "asInt", "as_int") {
        return i as f64;
    }
    0.0
}

fn parse_severity_json(rec: &Value) -> u8 {
    let Some(v) = rec
        .get("severityNumber")
        .or_else(|| rec.get("severity_number"))
    else {
        return 0;
    };
    if let Some(n) = value_to_u64(v) {
        return u8::try_from(n.min(24)).unwrap_or(0);
    }
    if let Some(s) = v.as_str() {
        let upper = s.to_ascii_uppercase();
        if upper.contains("FATAL") {
            return 21;
        }
        if upper.contains("ERROR") {
            return 17;
        }
        if upper.contains("WARN") {
            return 13;
        }
        if upper.contains("INFO") {
            return 9;
        }
        if upper.contains("DEBUG") {
            return 5;
        }
        if upper.contains("TRACE") {
            return 1;
        }
    }
    0
}

fn parse_span_kind_json(v: Option<&Value>) -> u8 {
    let Some(v) = v else { return 0 };
    if let Some(n) = value_to_u64(v) {
        return u8::try_from(n.min(5)).unwrap_or(0);
    }
    match v.as_str().unwrap_or("") {
        "SPAN_KIND_INTERNAL" => 1,
        "SPAN_KIND_SERVER" => 2,
        "SPAN_KIND_CLIENT" => 3,
        "SPAN_KIND_PRODUCER" => 4,
        "SPAN_KIND_CONSUMER" => 5,
        _ => 0,
    }
}

fn parse_status_json(v: Option<&Value>) -> (u8, String) {
    let Some(obj) = v else {
        return (0, String::new());
    };
    let msg = obj
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let code = match obj.get("code") {
        Some(c) if value_to_u64(c).is_some() => {
            u8::try_from(value_to_u64(c).unwrap_or(0).min(2)).unwrap_or(0)
        }
        Some(c) => match c.as_str().unwrap_or("") {
            "STATUS_CODE_OK" => 1,
            "STATUS_CODE_ERROR" => 2,
            _ => 0,
        },
        None => 0,
    };
    (code, msg)
}

fn parse_temporality_json(v: Option<&Value>) -> bool {
    let Some(v) = v else { return false };
    if let Some(n) = value_to_u64(v) {
        return n == 1;
    }
    v.as_str() == Some("AGGREGATION_TEMPORALITY_DELTA")
}

fn arr_field<'a>(v: &'a Value, camel: &str, snake: &str) -> &'a [Value] {
    v.get(camel)
        .or_else(|| v.get(snake))
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn str_field<'a>(v: &'a Value, camel: &str, snake: &str) -> Option<&'a str> {
    v.get(camel)
        .or_else(|| v.get(snake))
        .and_then(Value::as_str)
}

fn i64_field(v: &Value, camel: &str, snake: &str) -> Option<i64> {
    v.get(camel).or_else(|| v.get(snake)).and_then(value_to_i64)
}

fn u64_field(v: &Value, camel: &str, snake: &str) -> Option<u64> {
    v.get(camel).or_else(|| v.get(snake)).and_then(value_to_u64)
}

fn value_to_i64(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
}

fn value_to_u64(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|i| u64::try_from(i).ok()))
        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
}

fn value_to_f64(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
}

#[must_use]
pub fn parse_hex_16(hex: &str) -> Option<[u8; 16]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 32 {
        return None;
    }
    let mut out = [0_u8; 16];
    for i in 0..16 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

#[must_use]
pub fn parse_hex_u64(hex: &str) -> Option<u64> {
    let bytes = hex.as_bytes();
    if bytes.len() != 16 {
        return None;
    }
    let mut out = 0_u64;
    for &b in bytes {
        out = (out << 4) | u64::from(hex_nibble(b)?);
    }
    Some(out)
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
