//! OTLP/HTTP JSON decoders backed by `opentelemetry-proto`'s `serde` mapping.
//!
//! Normalizes incoming OTLP JSON (`camelCase`/`snake_case` keys, enum string names,
//! stringified numbers, and invalid-hex ID fallback) into the tonic protobuf
//! request types and delegates conversion directly to [`crate::otlp`].

use microscope_primitives::encoding::hex_nibble;
use opentelemetry_proto::tonic::{
    collector::{
        logs::v1::ExportLogsServiceRequest, metrics::v1::ExportMetricsServiceRequest,
        trace::v1::ExportTraceServiceRequest,
    },
    logs::v1::SeverityNumber,
    metrics::v1::{AggregationTemporality, metric},
    trace::v1::{span::SpanKind, status::StatusCode},
};
use serde_json::{Map, Number, Value};

use crate::{
    normalizer::{TelemetryEvent, unix_now_ns},
    otlp::{convert_otlp_logs, convert_otlp_metrics, convert_otlp_traces},
};

/// Decodes OTLP JSON `ExportLogsServiceRequest` into `TelemetryEvent`s.
pub fn decode_otlp_logs_json(bytes: &[u8]) -> crate::Result<Vec<TelemetryEvent>> {
    let mut root: Value = serde_json::from_slice(bytes)?;
    normalize_otlp_value(&mut root);
    let mut req: ExportLogsServiceRequest = serde_json::from_value(root)?;
    let now = unix_now_ns().cast_unsigned();
    for rl in &mut req.resource_logs {
        for sl in &mut rl.scope_logs {
            for rec in &mut sl.log_records {
                if rec.observed_time_unix_nano == 0 {
                    rec.observed_time_unix_nano = now;
                }
                if rec.severity_number == 0
                    && !rec.severity_text.is_empty()
                    && let Some(sev) = severity_text_to_num(&rec.severity_text)
                {
                    rec.severity_number = i32::from(sev);
                }
            }
        }
    }
    Ok(convert_otlp_logs(req))
}

/// Decodes OTLP JSON `ExportTraceServiceRequest` into `TelemetryEvent`s.
pub fn decode_otlp_traces_json(bytes: &[u8]) -> crate::Result<Vec<TelemetryEvent>> {
    let mut root: Value = serde_json::from_slice(bytes)?;
    normalize_otlp_value(&mut root);
    let mut req: ExportTraceServiceRequest = serde_json::from_value(root)?;
    for rs in &mut req.resource_spans {
        for ss in &mut rs.scope_spans {
            for sp in &mut ss.spans {
                for ev in &mut sp.events {
                    if ev.time_unix_nano == 0 {
                        ev.time_unix_nano = sp.start_time_unix_nano;
                    }
                }
            }
        }
    }
    Ok(convert_otlp_traces(req))
}

/// Decodes OTLP JSON `ExportMetricsServiceRequest` into `TelemetryEvent`s.
pub fn decode_otlp_metrics_json(bytes: &[u8]) -> crate::Result<Vec<TelemetryEvent>> {
    let mut root: Value = serde_json::from_slice(bytes)?;
    normalize_otlp_value(&mut root);
    let mut req: ExportMetricsServiceRequest = serde_json::from_value(root)?;
    let now = unix_now_ns().cast_unsigned();
    for rm in &mut req.resource_metrics {
        for sm in &mut rm.scope_metrics {
            for m in &mut sm.metrics {
                match m.data.as_mut() {
                    Some(metric::Data::Gauge(g)) => {
                        for dp in &mut g.data_points {
                            if dp.time_unix_nano == 0 {
                                dp.time_unix_nano = now;
                            }
                        }
                    }
                    Some(metric::Data::Sum(s)) => {
                        for dp in &mut s.data_points {
                            if dp.time_unix_nano == 0 {
                                dp.time_unix_nano = now;
                            }
                        }
                    }
                    Some(metric::Data::Histogram(h)) => {
                        for dp in &mut h.data_points {
                            if dp.time_unix_nano == 0 {
                                dp.time_unix_nano = now;
                            }
                        }
                    }
                    Some(metric::Data::ExponentialHistogram(eh)) => {
                        for dp in &mut eh.data_points {
                            if dp.time_unix_nano == 0 {
                                dp.time_unix_nano = now;
                            }
                        }
                    }
                    Some(metric::Data::Summary(sum)) => {
                        for dp in &mut sum.data_points {
                            if dp.time_unix_nano == 0 {
                                dp.time_unix_nano = now;
                            }
                        }
                    }
                    None => {}
                }
            }
        }
    }
    Ok(convert_otlp_metrics(req))
}

fn normalize_otlp_value(value: &mut Value) {
    match value {
        Value::Array(items) => {
            for item in items {
                normalize_otlp_value(item);
            }
        }
        Value::Object(map) => {
            let old = std::mem::take(map);
            let mut out = Map::with_capacity(old.len());
            for (key, mut val) in old {
                if val.is_null() {
                    continue;
                }
                let camel = snake_to_camel(&key);
                normalize_otlp_value(&mut val);
                normalize_field(&camel, &mut val);
                out.insert(camel, val);
            }
            *map = out;
        }
        _ => {}
    }
}

fn normalize_field(key: &str, val: &mut Value) {
    match key {
        "traceId" | "spanId" | "parentSpanId" => {
            let valid = val.as_str().is_some_and(|s| {
                s.len().is_multiple_of(2) && s.bytes().all(|b| b.is_ascii_hexdigit())
            });
            if !valid {
                *val = Value::String(String::new());
            }
        }
        "severityNumber" => normalize_enum_field(val, parse_severity_str),
        "kind" => normalize_enum_field(val, parse_span_kind_str),
        "code" => normalize_enum_field(val, parse_status_code_str),
        "aggregationTemporality" => normalize_enum_field(val, parse_temporality_str),
        "doubleValue" | "asDouble" | "sum" | "min" | "max" | "zeroThreshold" => {
            normalize_f64_field(val);
        }
        "explicitBounds" => {
            if let Value::Array(items) = val {
                for item in items {
                    normalize_f64_field(item);
                }
            }
        }
        "scale" | "offset" => normalize_i32_field(val),
        "arrayValue" => {
            if let Value::Object(obj) = val {
                obj.entry("values")
                    .or_insert_with(|| Value::Array(Vec::new()));
            }
        }
        "kvlistValue" => {
            if let Value::Object(obj) = val {
                let values = obj
                    .entry("values")
                    .or_insert_with(|| Value::Array(Vec::new()));
                ensure_kv_keys(values);
            }
        }
        "attributes" => ensure_kv_keys(val),
        _ => {}
    }
}

fn ensure_kv_keys(val: &mut Value) {
    if let Value::Array(items) = val {
        for item in items {
            if let Value::Object(obj) = item {
                obj.entry("key")
                    .or_insert_with(|| Value::String(String::new()));
            }
        }
    }
}

fn normalize_enum_field(val: &mut Value, parse_str: fn(&str) -> i32) {
    if let Some(s) = val.as_str() {
        *val = Value::Number(Number::from(parse_str(s)));
    }
}

fn normalize_f64_field(val: &mut Value) {
    if let Some(s) = val.as_str()
        && let Ok(f) = s.parse::<f64>()
        && let Some(num) = Number::from_f64(f)
    {
        *val = Value::Number(num);
    }
}

fn normalize_i32_field(val: &mut Value) {
    if let Some(s) = val.as_str()
        && let Ok(n) = s.parse::<i32>()
    {
        *val = Value::Number(Number::from(n));
    }
}

fn snake_to_camel(key: &str) -> String {
    if !key.contains('_') {
        return key.to_owned();
    }
    let mut out = String::with_capacity(key.len());
    let mut upper_next = false;
    for ch in key.chars() {
        if ch == '_' {
            upper_next = true;
        } else if upper_next {
            out.push(ch.to_ascii_uppercase());
            upper_next = false;
        } else {
            out.push(ch);
        }
    }
    out
}

fn parse_severity_str(s: &str) -> i32 {
    if let Some(sev) = SeverityNumber::from_str_name(s) {
        return sev as i32;
    }
    if let Ok(n) = s.parse::<i32>() {
        return n;
    }
    severity_text_to_num(s).map_or(0, i32::from)
}

fn parse_span_kind_str(s: &str) -> i32 {
    if let Some(kind) = SpanKind::from_str_name(s) {
        return kind as i32;
    }
    s.parse::<i32>().unwrap_or(0)
}

fn parse_status_code_str(s: &str) -> i32 {
    if let Some(code) = StatusCode::from_str_name(s) {
        return code as i32;
    }
    s.parse::<i32>().unwrap_or(0)
}

fn parse_temporality_str(s: &str) -> i32 {
    if let Some(temp) = AggregationTemporality::from_str_name(s) {
        return temp as i32;
    }
    s.parse::<i32>().unwrap_or(0)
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

#[must_use]
pub fn parse_hex_16(hex: &str) -> Option<[u8; 16]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 32 {
        return None;
    }
    let mut out = [0_u8; 16];
    for (dst, pair) in out.iter_mut().zip(bytes.as_chunks::<2>().0) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        *dst = (hi << 4) | lo;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalizer::MetricKindTag;

    #[test]
    fn logs_json_handles_snake_case_severity_text_fallback_and_hex_ids() {
        let payload = br#"{
          "resource_logs": [{
            "resource": {"attributes": [{"key": "service.name", "value": {"string_value": "api"}}]},
            "scope_logs": [{
              "scope": {"name": "logger"},
              "log_records": [{
                "time_unix_nano": "1700000000000000000",
                "severity_text": "WARN",
                "body": {"string_value": "slow query"},
                "trace_id": "4bf92f3577b34da6a3ce929d0e0e4736",
                "span_id": "00f067aa0ba902b7",
                "attributes": [{"key": "db.rows", "value": {"int_value": "42"}}]
              }, {
                "severityNumber": "SEVERITY_NUMBER_ERROR",
                "body": {"stringValue": "boom"},
                "traceId": "not-valid-hex"
              }]
            }]
          }]
        }"#;
        let events = decode_otlp_logs_json(payload).unwrap();
        assert_eq!(events.len(), 2);
        match &events[0] {
            TelemetryEvent::Log(l) => {
                assert_eq!(l.ts_ns, 1_700_000_000_000_000_000);
                assert_eq!(l.severity, 13);
                assert_eq!(l.severity_text, "WARN");
                assert_eq!(l.body, "slow query");
                assert_eq!(l.span_id, 0x00f0_67aa_0ba9_02b7);
                assert_eq!(l.sender.service, "api");
                assert_eq!(l.attrs.get("db.rows").map(String::as_str), Some("42"));
            }
            other => panic!("expected log, got {other:?}"),
        }
        match &events[1] {
            TelemetryEvent::Log(l) => {
                assert_eq!(l.severity, 17);
                assert_eq!(l.trace_id, [0; 16]);
                assert!(l.observed_ts_ns > 0);
            }
            other => panic!("expected log, got {other:?}"),
        }
    }

    #[test]
    fn metrics_json_handles_all_metric_kinds_and_string_enums() {
        let payload = br#"{
          "resource_metrics": [{
            "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "billing"}}]},
            "scope_metrics": [{
              "metrics": [
                {
                  "name": "cpu_load",
                  "gauge": {"data_points": [{"time_unix_nano": "100", "as_double": "0.75"}]}
                },
                {
                  "name": "reqs",
                  "sum": {
                    "aggregation_temporality": "AGGREGATION_TEMPORALITY_DELTA",
                    "is_monotonic": true,
                    "data_points": [{"as_int": "9"}]
                  }
                },
                {
                  "name": "lat",
                  "histogram": {
                    "aggregationTemporality": "AGGREGATION_TEMPORALITY_CUMULATIVE",
                    "dataPoints": [{
                      "timeUnixNano": "200",
                      "count": "3",
                      "sum": "1.5",
                      "explicitBounds": [0.1, "1.0"],
                      "bucketCounts": ["1", 2, "0"]
                    }]
                  }
                },
                {
                  "name": "exp_lat",
                  "exponential_histogram": {
                    "aggregation_temporality": 1,
                    "data_points": [{
                      "time_unix_nano": "300",
                      "count": "4",
                      "sum": 10.0,
                      "scale": "2",
                      "zero_count": "1",
                      "positive": {"offset": "0", "bucket_counts": ["1", "2"]}
                    }]
                  }
                }
              ]
            }]
          }]
        }"#;
        let events = decode_otlp_metrics_json(payload).unwrap();
        assert_eq!(events.len(), 4);
        match &events[0] {
            TelemetryEvent::Metric(m) => {
                assert_eq!(m.kind, MetricKindTag::Gauge);
                assert!((m.value - 0.75).abs() < f64::EPSILON);
                assert_eq!(m.ts_ns, 100);
            }
            other => panic!("expected gauge metric, got {other:?}"),
        }
        match &events[1] {
            TelemetryEvent::Metric(m) => {
                assert_eq!(m.kind, MetricKindTag::Counter);
                assert!(m.is_delta);
                assert!((m.value - 9.0).abs() < f64::EPSILON);
                assert!(m.ts_ns > 0);
            }
            other => panic!("expected sum metric, got {other:?}"),
        }
        match &events[2] {
            TelemetryEvent::Histogram(h) => {
                assert!(!h.is_delta);
                assert_eq!(h.count, 3);
                assert_eq!(h.bounds, vec![0.1, 1.0]);
                assert_eq!(h.counts, vec![1, 2, 0]);
            }
            other => panic!("expected histogram, got {other:?}"),
        }
        match &events[3] {
            TelemetryEvent::Histogram(h) => {
                assert!(h.is_delta);
                assert_eq!(h.scale, 2);
                assert_eq!(h.zero_count, 1);
                assert_eq!(h.counts, vec![1, 2]);
            }
            other => panic!("expected exp histogram, got {other:?}"),
        }
    }
}
