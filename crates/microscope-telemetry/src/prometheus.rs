//! Prometheus text/OpenMetrics parser, remote-write (`POST /api/v1/write`)
//! decoder, and periodic HTTP target scraper.

use std::{
    collections::BTreeMap,
    io::Read as _,
    sync::{Arc, RwLock},
    time::Duration,
};

use prost::Message as _;
use tokio::sync::{mpsc, watch};

use super::normalizer::{
    MetricKindTag, RawHistogram, RawMetric, RawSenderContext, TelemetryEvent, TelemetryStats,
    unix_now_ns,
};

/// Per-target safety caps from the plan.
pub const MAX_SCRAPE_BODY_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_SCRAPE_SAMPLES: usize = 50_000;
pub const MAX_LABELS_PER_SAMPLE: usize = 64;
const MAX_REMOTE_WRITE_UNCOMPRESSED: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScrapeTarget {
    pub url: String,
    pub job: String,
    pub project: Option<String>,
    pub service: Option<String>,
    pub namespace: String,
    pub pod: String,
    pub container: String,
}

/// Shared dynamic scrape targets updated by the K8s pod watcher
/// or `microscope run` listening-port auto-discovery.
pub type DynamicScrapeTargets = Arc<RwLock<Vec<ScrapeTarget>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PromFamilyType {
    Counter,
    Gauge,
    Histogram,
    Summary,
    Unknown,
}

#[derive(Default)]
struct HistBuilder {
    buckets: Vec<(f64, u64)>,
    inf_count: Option<u64>,
    sum: f64,
    count: Option<u64>,
    ts_ns: i64,
}

/// Result of parsing a Prometheus text / `OpenMetrics` exposition payload.
#[derive(Debug, Default)]
pub struct PromParseOutput {
    pub events: Vec<TelemetryEvent>,
    pub truncated_samples: u64,
    pub truncated_labels: u64,
}

/// Parses Prometheus text (0.0.4) and `OpenMetrics` (1.0) into `TelemetryEvent`s.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "single-pass Prometheus/OpenMetrics text exposition parser assembling histograms and summaries"
)]
pub fn parse_prometheus_text(
    body: &[u8],
    scrape_ts_ns: i64,
    base_ctx: &RawSenderContext,
) -> PromParseOutput {
    let mut out = PromParseOutput::default();
    let capped = if body.len() > MAX_SCRAPE_BODY_BYTES {
        &body[..MAX_SCRAPE_BODY_BYTES]
    } else {
        body
    };
    let text = String::from_utf8_lossy(capped);

    let mut types: BTreeMap<String, PromFamilyType> = BTreeMap::new();
    let mut units: BTreeMap<String, String> = BTreeMap::new();
    let mut histograms: BTreeMap<(String, BTreeMap<String, String>), HistBuilder> = BTreeMap::new();
    let mut sample_count = 0_usize;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix('#') {
            let rest = rest.trim_start();
            if let Some(after) = rest.strip_prefix("TYPE ") {
                let mut parts = after.split_whitespace();
                if let (Some(name), Some(ty)) = (parts.next(), parts.next()) {
                    let parsed = match ty {
                        "counter" => PromFamilyType::Counter,
                        "gauge" | "stateset" | "info" => PromFamilyType::Gauge,
                        "histogram" | "gaugehistogram" => PromFamilyType::Histogram,
                        "summary" => PromFamilyType::Summary,
                        _ => PromFamilyType::Unknown,
                    };
                    types.insert(name.to_owned(), parsed);
                }
            } else if let Some(after) = rest.strip_prefix("UNIT ") {
                let mut parts = after.split_whitespace();
                if let (Some(name), Some(unit)) = (parts.next(), parts.next()) {
                    units.insert(name.to_owned(), unit.to_owned());
                }
            }
            continue;
        }

        if sample_count >= MAX_SCRAPE_SAMPLES {
            out.truncated_samples = out.truncated_samples.saturating_add(1);
            continue;
        }

        let Some(mut parsed) = parse_sample_line(line, &mut out.truncated_labels) else {
            continue;
        };
        sample_count += 1;

        let ts_ns = parsed.ts_ns.unwrap_or(scrape_ts_ns);

        // Check if this belongs to a declared histogram family.
        if let Some(base) = parsed.name.strip_suffix("_bucket")
            && types.get(base) == Some(&PromFamilyType::Histogram)
            && let Some(le_str) = parsed.labels.remove("le")
        {
            let entry = histograms
                .entry((base.to_owned(), parsed.labels))
                .or_default();
            entry.ts_ns = ts_ns;
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "Prometheus histogram bucket counts are clamped non-negative before u64 conversion"
            )]
            let cnt = parsed.value.max(0.0) as u64;
            if le_str == "+Inf" || le_str.eq_ignore_ascii_case("inf") {
                entry.inf_count = Some(cnt);
            } else if let Ok(bound) = le_str.parse::<f64>()
                && bound.is_finite()
            {
                entry.buckets.push((bound, cnt));
            }
            continue;
        }
        if let Some(base) = parsed.name.strip_suffix("_sum")
            && types.get(base) == Some(&PromFamilyType::Histogram)
        {
            let entry = histograms
                .entry((base.to_owned(), parsed.labels))
                .or_default();
            entry.sum = parsed.value;
            entry.ts_ns = ts_ns;
            continue;
        }
        if let Some(base) = parsed.name.strip_suffix("_count")
            && types.get(base) == Some(&PromFamilyType::Histogram)
        {
            let entry = histograms
                .entry((base.to_owned(), parsed.labels))
                .or_default();
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "Prometheus histogram total count is clamped non-negative before u64 conversion"
            )]
            {
                entry.count = Some(parsed.value.max(0.0) as u64);
            }
            entry.ts_ns = ts_ns;
            continue;
        }

        // Regular scalar sample.
        let family_name = parsed
            .name
            .strip_suffix("_total")
            .or_else(|| parsed.name.strip_suffix("_created"))
            .unwrap_or(&parsed.name);
        let family_ty = types
            .get(&parsed.name)
            .or_else(|| types.get(family_name))
            .copied()
            .unwrap_or_else(|| {
                if parsed.name.ends_with("_total") {
                    PromFamilyType::Counter
                } else {
                    PromFamilyType::Gauge
                }
            });
        let kind = match family_ty {
            PromFamilyType::Counter => MetricKindTag::Counter,
            PromFamilyType::Summary
                if parsed.name.ends_with("_count") || parsed.name.ends_with("_sum") =>
            {
                MetricKindTag::Counter
            }
            _ => MetricKindTag::Gauge,
        };
        let unit = units
            .get(&parsed.name)
            .or_else(|| units.get(family_name))
            .cloned()
            .unwrap_or_default();

        out.events.push(TelemetryEvent::Metric(RawMetric {
            ts_ns,
            start_ts_ns: 0,
            name: parsed.name,
            kind,
            unit,
            is_delta: false,
            monotonic: kind == MetricKindTag::Counter,
            value: parsed.value,
            labels: parsed.labels,
            sender: base_ctx.clone(),
        }));
    }

    // Finalize assembled histograms (convert Prometheus cumulative `le` buckets
    // into non-cumulative per-bucket counts).
    for ((name, labels), mut hb) in histograms {
        hb.buckets.sort_by(|a, b| a.0.total_cmp(&b.0));
        hb.buckets.dedup_by(|a, b| a.0.to_bits() == b.0.to_bits());
        let mut bounds = Vec::with_capacity(hb.buckets.len());
        let mut counts = Vec::with_capacity(hb.buckets.len() + 1);
        let mut prev_cum = 0_u64;
        for (bound, cum) in hb.buckets {
            bounds.push(bound);
            counts.push(cum.saturating_sub(prev_cum));
            prev_cum = prev_cum.max(cum);
        }
        let total_count = hb.count.or(hb.inf_count).unwrap_or(prev_cum);
        counts.push(total_count.saturating_sub(prev_cum));
        let unit = units.get(&name).cloned().unwrap_or_default();
        out.events.push(TelemetryEvent::Histogram(RawHistogram {
            ts_ns: if hb.ts_ns == 0 {
                scrape_ts_ns
            } else {
                hb.ts_ns
            },
            start_ts_ns: 0,
            name,
            unit,
            is_delta: false,
            count: total_count,
            sum: hb.sum,
            scale: i8::MIN,
            bounds,
            counts,
            zero_count: 0,
            positive_offset: 0,
            negative_offset: 0,
            negative_counts: Vec::new(),
            labels,
            sender: base_ctx.clone(),
        }));
    }

    out
}

struct ParsedSample {
    name: String,
    labels: BTreeMap<String, String>,
    value: f64,
    ts_ns: Option<i64>,
}

fn parse_sample_line(line: &str, truncated_labels: &mut u64) -> Option<ParsedSample> {
    let bytes = line.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() && !bytes[pos].is_ascii_whitespace() && bytes[pos] != b'{' {
        pos += 1;
    }
    if pos == 0 {
        return None;
    }
    let name = line[..pos].to_owned();
    let mut labels = BTreeMap::new();

    if pos < bytes.len() && bytes[pos] == b'{' {
        pos += 1; // skip '{'
        loop {
            while pos < bytes.len() && (bytes[pos].is_ascii_whitespace() || bytes[pos] == b',') {
                pos += 1;
            }
            if pos >= bytes.len() {
                return None;
            }
            if bytes[pos] == b'}' {
                pos += 1;
                break;
            }
            let key_start = pos;
            while pos < bytes.len() && bytes[pos] != b'=' && bytes[pos] != b'}' {
                pos += 1;
            }
            if pos >= bytes.len() || bytes[pos] != b'=' {
                return None;
            }
            let key = line[key_start..pos].trim();
            pos += 1; // skip '='
            while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                pos += 1;
            }
            if pos >= bytes.len() || bytes[pos] != b'"' {
                return None;
            }
            pos += 1; // skip '"'
            let mut val = String::new();
            let mut closed = false;
            while pos < bytes.len() {
                let ch = line[pos..].chars().next()?;
                pos += ch.len_utf8();
                if ch == '"' {
                    closed = true;
                    break;
                }
                if ch == '\\' && pos < bytes.len() {
                    let esc = line[pos..].chars().next()?;
                    pos += esc.len_utf8();
                    match esc {
                        'n' => val.push('\n'),
                        '\\' => val.push('\\'),
                        '"' => val.push('"'),
                        other => {
                            val.push('\\');
                            val.push(other);
                        }
                    }
                } else {
                    val.push(ch);
                }
            }
            if !closed {
                return None;
            }
            if !key.is_empty() {
                if labels.len() < MAX_LABELS_PER_SAMPLE || labels.contains_key(key) {
                    labels.insert(key.to_owned(), val);
                } else {
                    *truncated_labels = truncated_labels.saturating_add(1);
                }
            }
        }
    }

    // Strip optional OpenMetrics exemplar `# { ... }`.
    let rest = line[pos..].trim_start();
    let rest = rest
        .split_once('#')
        .map_or(rest, |(before, _)| before)
        .trim();
    let mut toks = rest.split_whitespace();
    let val_str = toks.next()?;
    let value = parse_prom_f64(val_str)?;

    let ts_ns = toks.next().and_then(parse_prom_timestamp_ns);
    Some(ParsedSample {
        name,
        labels,
        value,
        ts_ns,
    })
}

fn parse_prom_f64(s: &str) -> Option<f64> {
    if s.eq_ignore_ascii_case("nan") {
        Some(f64::NAN)
    } else if s.eq_ignore_ascii_case("+inf") || s.eq_ignore_ascii_case("inf") {
        Some(f64::INFINITY)
    } else if s.eq_ignore_ascii_case("-inf") {
        Some(f64::NEG_INFINITY)
    } else {
        s.parse::<f64>().ok()
    }
}

fn parse_prom_timestamp_ns(s: &str) -> Option<i64> {
    s.parse::<i64>().map_or_else(
        |_| {
            s.parse::<f64>()
                .ok()
                .filter(|fv| fv.is_finite() && *fv > 0.0)
                .map(|fv| {
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "OpenMetrics fractional seconds timestamp scales to integer nanoseconds"
                    )]
                    let ns = (fv * 1_000_000_000.0) as i64;
                    ns
                })
        },
        |iv| {
            // Prometheus text timestamps are milliseconds since epoch (~1.7e12).
            // OpenMetrics integer timestamps are seconds (~1.7e9).
            if iv.abs() >= 100_000_000_000 {
                Some(iv.saturating_mul(1_000_000))
            } else {
                Some(iv.saturating_mul(1_000_000_000))
            }
        },
    )
}

// ---------------------------------------------------------------------------
// Prometheus Remote Write (Snappy block + prost WriteRequest)
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, prost::Message)]
pub struct PromWriteRequest {
    #[prost(message, repeated, tag = "1")]
    pub timeseries: Vec<PromTimeSeries>,
    #[prost(message, repeated, tag = "3")]
    pub metadata: Vec<PromMetricMetadata>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct PromTimeSeries {
    #[prost(message, repeated, tag = "1")]
    pub labels: Vec<PromLabel>,
    #[prost(message, repeated, tag = "2")]
    pub samples: Vec<PromSample>,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct PromLabel {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(string, tag = "2")]
    pub value: String,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct PromSample {
    #[prost(double, tag = "1")]
    pub value: f64,
    #[prost(int64, tag = "2")]
    pub timestamp: i64,
}

#[derive(Clone, PartialEq, Eq, prost::Message)]
pub struct PromMetricMetadata {
    #[prost(int32, tag = "1")]
    pub r#type: i32,
    #[prost(string, tag = "2")]
    pub metric_family_name: String,
    #[prost(string, tag = "5")]
    pub unit: String,
}

/// Decodes a Snappy-block-compressed Prometheus Remote Write `WriteRequest`.
pub fn decode_remote_write(
    snappy_body: &[u8],
    base_ctx: &RawSenderContext,
) -> crate::Result<Vec<TelemetryEvent>> {
    let expected_len =
        snap::raw::decompress_len(snappy_body).map_err(crate::Error::SnappyHeader)?;
    if expected_len > MAX_REMOTE_WRITE_UNCOMPRESSED {
        return Err(crate::Error::RemoteWriteTooLarge {
            actual: expected_len,
            max: MAX_REMOTE_WRITE_UNCOMPRESSED,
        });
    }
    let mut decoder = snap::raw::Decoder::new();
    let proto_bytes = decoder
        .decompress_vec(snappy_body)
        .map_err(crate::Error::SnappyDecompress)?;
    decode_remote_write_proto(&proto_bytes, base_ctx)
}

/// Decodes an already-decompressed `PromWriteRequest` protobuf payload.
pub fn decode_remote_write_proto(
    proto_bytes: &[u8],
    base_ctx: &RawSenderContext,
) -> crate::Result<Vec<TelemetryEvent>> {
    let req = PromWriteRequest::decode(proto_bytes).map_err(crate::Error::PromProtobuf)?;

    let mut meta_types: BTreeMap<String, i32> = BTreeMap::new();
    let mut meta_units: BTreeMap<String, String> = BTreeMap::new();
    for m in req.metadata {
        meta_types.insert(m.metric_family_name.clone(), m.r#type);
        if !m.unit.is_empty() {
            meta_units.insert(m.metric_family_name, m.unit);
        }
    }

    let mut out = Vec::new();
    for ts in req.timeseries {
        let mut name = String::new();
        let mut labels = BTreeMap::new();
        let mut ctx = base_ctx.clone();
        for l in ts.labels {
            if l.name == "__name__" {
                name = l.value;
            } else if l.name == "service" || (l.name == "job" && ctx.service.is_empty()) {
                ctx.service = l.value;
            } else if l.name == "env" || l.name == "environment" {
                ctx.env = l.value;
            } else if l.name == "namespace" && ctx.namespace.is_empty() {
                ctx.namespace = l.value;
            } else if l.name == "pod" {
                ctx.resource.insert("k8s.pod.name".to_owned(), l.value);
            } else if labels.len() < MAX_LABELS_PER_SAMPLE {
                labels.insert(l.name, l.value);
            }
        }
        if name.is_empty() {
            continue;
        }
        let family = name.strip_suffix("_total").unwrap_or(&name);
        let meta_ty = meta_types
            .get(&name)
            .or_else(|| meta_types.get(family))
            .copied();
        // Prometheus MetricType: 1 = COUNTER, 2 = GAUGE, 3 = HISTOGRAM, ...
        let kind = match meta_ty {
            Some(1) => MetricKindTag::Counter,
            Some(2) => MetricKindTag::Gauge,
            _ if name.ends_with("_total") => MetricKindTag::Counter,
            _ => MetricKindTag::Gauge,
        };
        let unit = meta_units
            .get(&name)
            .or_else(|| meta_units.get(family))
            .cloned()
            .unwrap_or_default();

        for sample in ts.samples {
            out.push(TelemetryEvent::Metric(RawMetric {
                ts_ns: sample.timestamp.saturating_mul(1_000_000),
                start_ts_ns: 0,
                name: name.clone(),
                kind,
                unit: unit.clone(),
                is_delta: false,
                monotonic: kind == MetricKindTag::Counter,
                value: sample.value,
                labels: labels.clone(),
                sender: ctx.clone(),
            }));
        }
    }
    Ok(out)
}

/// Performs one bounded HTTP GET scrape of a Prometheus `/metrics` endpoint.
pub fn scrape_once(target: &ScrapeTarget, timeout: Duration) -> crate::Result<PromParseOutput> {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .build();
    let agent = ureq::Agent::new_with_config(config);
    let mut resp = agent
        .get(&target.url)
        .header(
            "Accept",
            "application/openmetrics-text;version=1.0.0, text/plain;version=0.0.4;q=0.5, */*;q=0.1",
        )
        .call()?;
    let mut buf = Vec::new();
    resp.body_mut()
        .as_reader()
        .take((MAX_SCRAPE_BODY_BYTES + 1) as u64)
        .read_to_end(&mut buf)?;
    let mut ctx = RawSenderContext {
        project: target.project.clone(),
        service: target
            .service
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| target.job.clone()),
        namespace: target.namespace.clone(),
        container: target.container.clone(),
        ..RawSenderContext::default()
    };
    if !target.pod.is_empty() {
        ctx.resource
            .insert("k8s.pod.name".to_owned(), target.pod.clone());
    }
    Ok(parse_prometheus_text(&buf, unix_now_ns(), &ctx))
}

/// Spawns the periodic Prometheus scraper loop on the Tokio runtime.
pub fn spawn_scraper(
    static_targets: Vec<ScrapeTarget>,
    dynamic_targets: DynamicScrapeTargets,
    interval: Duration,
    tx: mpsc::Sender<TelemetryEvent>,
    stats: Arc<TelemetryStats>,
    mut stop: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let scrape_timeout = Duration::from_secs(10).min(interval);

        loop {
            tokio::select! {
                _ = stop.changed() => {
                    if *stop.borrow() {
                        break;
                    }
                }
                _ = tick.tick() => {
                    let mut all = static_targets.clone();
                    if let Ok(dyn_list) = dynamic_targets.read() {
                        all.extend(dyn_list.iter().cloned());
                    }
                    for target in all {
                        if *stop.borrow() {
                            break;
                        }
                        let tx_c = tx.clone();
                        let stats_c = Arc::clone(&stats);
                        let res = tokio::task::spawn_blocking(move || scrape_once(&target, scrape_timeout)).await;
                        match res {
                            Ok(Ok(parsed)) => {
                                if parsed.truncated_samples > 0 {
                                    stats_c.record_truncation("prometheus_scrape", "max_samples", parsed.truncated_samples);
                                }
                                if parsed.truncated_labels > 0 {
                                    stats_c.record_truncation("prometheus_scrape", "max_labels", parsed.truncated_labels);
                                }
                                for ev in parsed.events {
                                    if tx_c.try_send(ev).is_err() {
                                        stats_c.record_drop("prometheus_scrape", "queue_full", 1);
                                    }
                                }
                            }
                            Ok(Err(_)) | Err(_) => {
                                stats_c.record_drop("prometheus_scrape", "scrape_error", 1);
                            }
                        }
                    }
                }
            }
        }
    });
}

/// Fuzz entry point for Prometheus text / `OpenMetrics` parsing.
pub fn fuzz_prom_text(data: &[u8]) {
    let _ = parse_prometheus_text(
        data,
        1_700_000_000_000_000_000,
        &RawSenderContext::default(),
    );
}

/// Fuzz entry point for Prometheus remote write (Snappy + protobuf).
pub fn fuzz_prom_remote_write(data: &[u8]) {
    let _ = decode_remote_write(data, &RawSenderContext::default());
}

#[cfg(test)]
#[expect(
    clippy::float_cmp,
    reason = "unit tests assert exact parsed f64 values from synthetic text exposition"
)]
mod tests {
    use super::*;

    #[test]
    fn parses_openmetrics_counters_gauges_histograms_and_exemplars() {
        let body = br#"# HELP http_requests_total Total HTTP requests
# TYPE http_requests_total counter
# UNIT http_requests_total requests
http_requests_total{method="GET",path="/a\"b"} 42 1700000000.5 # {trace_id="abc"} 1 1700000000.5
# TYPE mem_bytes gauge
mem_bytes{host="n1"} 1048576
# TYPE req_dur histogram
# UNIT req_dur seconds
req_dur_bucket{route="/pay",le="0.1"} 5
req_dur_bucket{route="/pay",le="0.5"} 12
req_dur_bucket{route="/pay",le="+Inf"} 15
req_dur_sum{route="/pay"} 4.25
req_dur_count{route="/pay"} 15
# EOF
"#;
        let ctx = RawSenderContext {
            service: "billing".into(),
            ..RawSenderContext::default()
        };
        let out = parse_prometheus_text(body, 1_700_000_000_000_000_000, &ctx);
        assert_eq!(out.truncated_samples, 0);
        assert_eq!(out.events.len(), 3);

        let counter = out
            .events
            .iter()
            .find_map(|e| match e {
                TelemetryEvent::Metric(m) if m.name == "http_requests_total" => Some(m),
                _ => None,
            })
            .unwrap();
        assert_eq!(counter.kind, MetricKindTag::Counter);
        assert_eq!(counter.value, 42.0);
        assert_eq!(
            counter.labels.get("path").map(String::as_str),
            Some("/a\"b")
        );
        assert_eq!(counter.ts_ns, 1_700_000_000_500_000_000);

        let hist = out
            .events
            .iter()
            .find_map(|e| match e {
                TelemetryEvent::Histogram(h) if h.name == "req_dur" => Some(h),
                _ => None,
            })
            .unwrap();
        assert_eq!(hist.bounds, vec![0.1, 0.5]);
        assert_eq!(hist.counts, vec![5, 7, 3]);
        assert_eq!(hist.count, 15);
        assert_eq!(hist.sum, 4.25);
        assert_eq!(hist.unit, "seconds");
    }

    #[test]
    fn decodes_snappy_remote_write_request() {
        let req = PromWriteRequest {
            timeseries: vec![PromTimeSeries {
                labels: vec![
                    PromLabel {
                        name: "__name__".into(),
                        value: "orders_total".into(),
                    },
                    PromLabel {
                        name: "service".into(),
                        value: "checkout".into(),
                    },
                    PromLabel {
                        name: "code".into(),
                        value: "200".into(),
                    },
                ],
                samples: vec![PromSample {
                    value: 99.0,
                    timestamp: 1_700_000_001_000,
                }],
            }],
            metadata: vec![PromMetricMetadata {
                r#type: 1,
                metric_family_name: "orders".into(),
                unit: "1".into(),
            }],
        };
        let proto = req.encode_to_vec();
        let compressed = snap::raw::Encoder::new().compress_vec(&proto).unwrap();
        let events = decode_remote_write(&compressed, &RawSenderContext::default()).unwrap();
        assert_eq!(events.len(), 1);
        match &events[0] {
            TelemetryEvent::Metric(m) => {
                assert_eq!(m.name, "orders_total");
                assert_eq!(m.kind, MetricKindTag::Counter);
                assert_eq!(m.value, 99.0);
                assert_eq!(m.sender.service, "checkout");
                assert_eq!(m.labels.get("code").map(String::as_str), Some("200"));
            }
            _ => panic!("expected metric"),
        }
    }
}
