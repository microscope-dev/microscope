//! Explicit OTLP/HTTP JSON decoders implementing the OpenTelemetry JSON
//! protobuf mapping: lowercase-hex `traceId`/`spanId` and string-or-number
//! 64-bit integers.

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::Value;

use super::normalizer::{
    MetricKindTag, RawHistogram, RawLog, RawMetric, RawSenderContext, RawSpan, RawSpanEvent,
    RawSpanLink, TelemetryEvent, unix_now_ns,
};

#[derive(Deserialize, Default)]
#[expect(
    clippy::struct_field_names,
    reason = "field names match OTLP JSON protobuf schema (string_value, int_value, ...)"
)]
struct JsonAnyValue {
    #[serde(default, rename = "stringValue", alias = "string_value")]
    string_value: Option<String>,
    #[serde(default, rename = "intValue", alias = "int_value")]
    int_value: Option<StrOrI64>,
    #[serde(default, rename = "doubleValue", alias = "double_value")]
    double_value: Option<StrOrF64>,
    #[serde(default, rename = "boolValue", alias = "bool_value")]
    bool_value: Option<bool>,
    #[serde(default, rename = "bytesValue", alias = "bytes_value")]
    bytes_value: Option<String>,
    #[serde(default, rename = "arrayValue", alias = "array_value")]
    array_value: Option<Value>,
    #[serde(default, rename = "kvlistValue", alias = "kvlist_value")]
    kvlist_value: Option<Value>,
}

impl JsonAnyValue {
    fn into_string(self) -> String {
        if let Some(s) = self.string_value {
            return s;
        }
        if let Some(n) = self.int_value {
            return n.0.to_string();
        }
        if let Some(f) = self.double_value {
            return f.0.to_string();
        }
        if let Some(b) = self.bool_value {
            return b.to_string();
        }
        if let Some(s) = self.bytes_value {
            return s;
        }
        if let Some(v) = self.array_value {
            return v.to_string();
        }
        if let Some(v) = self.kvlist_value {
            return v.to_string();
        }
        String::new()
    }
}

#[derive(Default)]
struct StrOrI64(i64);

impl<'de> Deserialize<'de> for StrOrI64 {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = StrOrI64;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an integer or stringified integer")
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(StrOrI64(v))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(StrOrI64(i64::try_from(v).unwrap_or(0)))
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(StrOrI64(v.parse::<i64>().unwrap_or(0)))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(StrOrI64(0))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(StrOrI64(0))
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Default)]
struct StrOrF64(f64);

impl<'de> Deserialize<'de> for StrOrF64 {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = StrOrF64;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a float or stringified float")
            }
            fn visit_f64<E>(self, v: f64) -> Result<Self::Value, E> {
                Ok(StrOrF64(v))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "OTLP JSON numeric metric fields widen integer samples to f64"
                )]
                Ok(StrOrF64(v as f64))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "OTLP JSON numeric metric fields widen unsigned integer samples to f64"
                )]
                Ok(StrOrF64(v as f64))
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(StrOrF64(v.parse::<f64>().unwrap_or(0.0)))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(StrOrF64(0.0))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(StrOrF64(0.0))
            }
        }
        deserializer.deserialize_any(V)
    }
}

enum StrOrU64 {
    Uint(u64),
    Int(i64),
    Str(String),
}

impl<'de> Deserialize<'de> for StrOrU64 {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = StrOrU64;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an integer or enum string")
            }
            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(StrOrU64::Uint(v))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(StrOrU64::Int(v))
            }
            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(StrOrU64::Str(v.to_owned()))
            }
            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(StrOrU64::Str(v))
            }
            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(StrOrU64::Uint(0))
            }
            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(StrOrU64::Uint(0))
            }
        }
        deserializer.deserialize_any(V)
    }
}

#[derive(Deserialize, Default)]
struct JsonKv {
    #[serde(default)]
    key: String,
    #[serde(default)]
    value: Option<JsonAnyValue>,
}

fn kv_vec_to_map(kvs: Vec<JsonKv>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for kv in kvs {
        if kv.key.is_empty() {
            continue;
        }
        let val = kv.value.map(JsonAnyValue::into_string).unwrap_or_default();
        map.insert(kv.key, val);
    }
    map
}

#[derive(Deserialize, Default)]
struct JsonResource {
    #[serde(default)]
    attributes: Vec<JsonKv>,
}

#[derive(Deserialize, Default)]
struct JsonScope {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize, Default)]
struct JsonLogsRequest {
    #[serde(default, rename = "resourceLogs", alias = "resource_logs")]
    resource_logs: Vec<JsonResourceLogs>,
}

#[derive(Deserialize, Default)]
struct JsonResourceLogs {
    #[serde(default)]
    resource: Option<JsonResource>,
    #[serde(default, rename = "scopeLogs", alias = "scope_logs")]
    scope_logs: Vec<JsonScopeLogs>,
}

#[derive(Deserialize, Default)]
struct JsonScopeLogs {
    #[serde(default)]
    scope: Option<JsonScope>,
    #[serde(default, rename = "logRecords", alias = "log_records")]
    log_records: Vec<JsonLogRecord>,
}

#[derive(Deserialize, Default)]
struct JsonLogRecord {
    #[serde(default, rename = "timeUnixNano", alias = "time_unix_nano")]
    time_unix_nano: Option<StrOrI64>,
    #[serde(
        default,
        rename = "observedTimeUnixNano",
        alias = "observed_time_unix_nano"
    )]
    observed_time_unix_nano: Option<StrOrI64>,
    #[serde(default, rename = "severityNumber", alias = "severity_number")]
    severity_number: Option<StrOrU64>,
    #[serde(default, rename = "severityText", alias = "severity_text")]
    severity_text: String,
    #[serde(default)]
    body: Option<JsonAnyValue>,
    #[serde(default, rename = "traceId", alias = "trace_id")]
    trace_id: String,
    #[serde(default, rename = "spanId", alias = "span_id")]
    span_id: String,
    #[serde(default, rename = "eventName", alias = "event_name")]
    event_name: Option<String>,
    #[serde(default)]
    attributes: Vec<JsonKv>,
}

fn parse_severity_typed(num: Option<&StrOrU64>, text: &str) -> u8 {
    if let Some(v) = num {
        match v {
            StrOrU64::Uint(n) => return u8::try_from((*n).min(24)).unwrap_or(0),
            StrOrU64::Int(n) => return u8::try_from((*n).clamp(0, 24)).unwrap_or(0),
            StrOrU64::Str(s) => {
                if let Ok(n) = s.parse::<u64>() {
                    return u8::try_from(n.min(24)).unwrap_or(0);
                }
                if let Some(mapped) = severity_text_to_num(s) {
                    return mapped;
                }
            }
        }
    }
    severity_text_to_num(text).unwrap_or(0)
}

fn severity_text_to_num(text: &str) -> Option<u8> {
    if text.is_empty() {
        return None;
    }
    let upper = text.to_ascii_uppercase();
    if upper.contains("FATAL") || upper.contains("CRIT") {
        Some(21)
    } else if upper.contains("ERROR") || upper.contains("ERR") {
        Some(17)
    } else if upper.contains("WARN") {
        Some(13)
    } else if upper.contains("INFO") {
        Some(9)
    } else if upper.contains("DEBUG") {
        Some(5)
    } else if upper.contains("TRACE") {
        Some(1)
    } else {
        None
    }
}

/// Decodes OTLP JSON `ExportLogsServiceRequest` into `TelemetryEvent`s.
pub fn decode_otlp_logs_json(bytes: &[u8]) -> crate::Result<Vec<TelemetryEvent>> {
    let root: JsonLogsRequest = serde_json::from_slice(bytes)?;
    let mut out = Vec::new();
    let now = unix_now_ns();
    for rl in root.resource_logs {
        let res_ctx = RawSenderContext::from_otlp_resource(
            rl.resource
                .map_or_else(BTreeMap::new, |r| kv_vec_to_map(r.attributes)),
        );
        for sl in rl.scope_logs {
            let scope = sl.scope.map_or_else(String::new, |s| s.name);
            out.reserve(sl.log_records.len());
            for rec in sl.log_records {
                let ts_ns = rec.time_unix_nano.map_or(0, |v| v.0);
                let obs_ns = rec.observed_time_unix_nano.map_or(now, |v| v.0);
                let effective_ts = if ts_ns != 0 { ts_ns } else { obs_ns };
                let severity =
                    parse_severity_typed(rec.severity_number.as_ref(), &rec.severity_text);
                let body = rec.body.map(JsonAnyValue::into_string).unwrap_or_default();
                let trace_id = parse_hex_16(&rec.trace_id).unwrap_or([0; 16]);
                let span_id = parse_hex_u64(&rec.span_id).unwrap_or(0);
                let attrs = kv_vec_to_map(rec.attributes);
                let event = rec
                    .event_name
                    .or_else(|| attrs.get("event.name").cloned())
                    .unwrap_or_default();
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
    Ok(out)
}

#[derive(Deserialize, Default)]
struct JsonTracesRequest {
    #[serde(default, rename = "resourceSpans", alias = "resource_spans")]
    resource_spans: Vec<JsonResourceSpans>,
}

#[derive(Deserialize, Default)]
struct JsonResourceSpans {
    #[serde(default)]
    resource: Option<JsonResource>,
    #[serde(default, rename = "scopeSpans", alias = "scope_spans")]
    scope_spans: Vec<JsonScopeSpans>,
}

#[derive(Deserialize, Default)]
struct JsonScopeSpans {
    #[serde(default)]
    scope: Option<JsonScope>,
    #[serde(default)]
    spans: Vec<JsonSpan>,
}

#[derive(Deserialize, Default)]
struct JsonSpanStatus {
    #[serde(default)]
    code: Option<StrOrU64>,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize, Default)]
struct JsonSpanEvent {
    #[serde(default, rename = "timeUnixNano", alias = "time_unix_nano")]
    time_unix_nano: Option<StrOrI64>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    attributes: Vec<JsonKv>,
}

#[derive(Deserialize, Default)]
struct JsonSpanLink {
    #[serde(default, rename = "traceId", alias = "trace_id")]
    trace_id: String,
    #[serde(default, rename = "spanId", alias = "span_id")]
    span_id: String,
    #[serde(default)]
    attributes: Vec<JsonKv>,
}

#[derive(Deserialize, Default)]
struct JsonSpan {
    #[serde(default, rename = "startTimeUnixNano", alias = "start_time_unix_nano")]
    start_time_unix_nano: Option<StrOrI64>,
    #[serde(default, rename = "endTimeUnixNano", alias = "end_time_unix_nano")]
    end_time_unix_nano: Option<StrOrI64>,
    #[serde(default, rename = "traceId", alias = "trace_id")]
    trace_id: String,
    #[serde(default, rename = "spanId", alias = "span_id")]
    span_id: String,
    #[serde(default, rename = "parentSpanId", alias = "parent_span_id")]
    parent_span_id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    kind: Option<StrOrU64>,
    #[serde(default)]
    status: Option<JsonSpanStatus>,
    #[serde(default)]
    attributes: Vec<JsonKv>,
    #[serde(default)]
    events: Vec<JsonSpanEvent>,
    #[serde(default)]
    links: Vec<JsonSpanLink>,
}

fn parse_span_kind_typed(v: Option<&StrOrU64>) -> u8 {
    match v {
        Some(StrOrU64::Uint(n)) => u8::try_from((*n).min(5)).unwrap_or(0),
        Some(StrOrU64::Int(n)) => u8::try_from((*n).clamp(0, 5)).unwrap_or(0),
        Some(StrOrU64::Str(s)) => match s.as_str() {
            "SPAN_KIND_INTERNAL" => 1,
            "SPAN_KIND_SERVER" => 2,
            "SPAN_KIND_CLIENT" => 3,
            "SPAN_KIND_PRODUCER" => 4,
            "SPAN_KIND_CONSUMER" => 5,
            other => other.parse::<u8>().ok().map_or(0, |n| n.min(5)),
        },
        None => 0,
    }
}

fn parse_status_typed(v: Option<JsonSpanStatus>) -> (u8, String) {
    let Some(st) = v else {
        return (0, String::new());
    };
    let code = match st.code {
        Some(StrOrU64::Uint(n)) => u8::try_from(n.min(2)).unwrap_or(0),
        Some(StrOrU64::Int(n)) => u8::try_from(n.clamp(0, 2)).unwrap_or(0),
        Some(StrOrU64::Str(s)) => match s.as_str() {
            "STATUS_CODE_OK" => 1,
            "STATUS_CODE_ERROR" => 2,
            other => other.parse::<u8>().ok().map_or(0, |n| n.min(2)),
        },
        None => 0,
    };
    (code, st.message)
}

/// Decodes OTLP JSON `ExportTraceServiceRequest` into `TelemetryEvent`s.
pub fn decode_otlp_traces_json(bytes: &[u8]) -> crate::Result<Vec<TelemetryEvent>> {
    let root: JsonTracesRequest = serde_json::from_slice(bytes)?;
    let mut out = Vec::new();
    for rs in root.resource_spans {
        let res_ctx = RawSenderContext::from_otlp_resource(
            rs.resource
                .map_or_else(BTreeMap::new, |r| kv_vec_to_map(r.attributes)),
        );
        for ss in rs.scope_spans {
            let scope = ss.scope.map_or_else(String::new, |s| s.name);
            out.reserve(ss.spans.len());
            for sp in ss.spans {
                let start_ns = sp.start_time_unix_nano.map_or(0, |v| v.0);
                let end_ns = sp.end_time_unix_nano.map_or(start_ns, |v| v.0);
                let duration_ns = end_ns.saturating_sub(start_ns).max(0).cast_unsigned();
                let trace_id = parse_hex_16(&sp.trace_id).unwrap_or([0; 16]);
                let span_id = parse_hex_u64(&sp.span_id).unwrap_or(0);
                let parent_span_id = parse_hex_u64(&sp.parent_span_id).unwrap_or(0);
                let kind = parse_span_kind_typed(sp.kind.as_ref());
                let (status, status_message) = parse_status_typed(sp.status);
                let attrs = kv_vec_to_map(sp.attributes);

                let events = sp
                    .events
                    .into_iter()
                    .map(|ev| RawSpanEvent {
                        ts_ns: ev.time_unix_nano.map_or(start_ns, |v| v.0),
                        name: ev.name,
                        attrs: kv_vec_to_map(ev.attributes),
                    })
                    .collect();
                let links = sp
                    .links
                    .into_iter()
                    .map(|lk| RawSpanLink {
                        trace_id: parse_hex_16(&lk.trace_id).unwrap_or([0; 16]),
                        span_id: parse_hex_u64(&lk.span_id).unwrap_or(0),
                        attrs: kv_vec_to_map(lk.attributes),
                    })
                    .collect();

                out.push(TelemetryEvent::Span(RawSpan {
                    ts_ns: start_ns,
                    duration_ns,
                    trace_id,
                    span_id,
                    parent_span_id,
                    name: sp.name,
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
#[expect(
    clippy::too_many_lines,
    reason = "decodes gauge, sum, histogram, exponentialHistogram, and summary OTLP JSON variants"
)]
pub fn decode_otlp_metrics_json(bytes: &[u8]) -> crate::Result<Vec<TelemetryEvent>> {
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

#[expect(
    clippy::cast_precision_loss,
    reason = "OTLP JSON int64 metric samples are represented as f64 in RawMetric"
)]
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
