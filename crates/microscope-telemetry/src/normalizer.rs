//! Telemetry normalizer: identity enrichment, counter/histogram increase state
//! machine, hard record limits, scrubbing, self-metrics, and decoupled 5-second
//! chunk cutting into a `TelemetrySink`.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError, RwLock},
};

use microscope_cloud_wire::select::{
    ProcessMetadata, RuleAction, SelectionRule, SignalSet, rule_matches,
};
pub use microscope_cloud_wire::unix_now_ns;
use microscope_data::{
    object::{
        DEFAULT_ZSTD_LEVEL, LogRecord, LogsChunk, MAX_ATTR_VALUE_BYTES, MAX_ATTRS_PER_RECORD,
        MAX_LOG_BODY_BYTES, MetricHistogramRecord, MetricPointRecord, MetricSeriesRecord,
        MetricsChunk, MultipartPart, Signal, SpanEventRecord, SpanLinkRecord, SpanRecord,
        TelemetryMeta, TracesChunk, compute_series_hash, encode_logs_sections,
        encode_metrics_sections, encode_multipart_post, encode_traces_sections,
    },
    sanitize::{Sanitizer, sanitize_logs_chunk, sanitize_metrics_chunk, sanitize_traces_chunk},
};
use serde::{Deserialize, Serialize};

use super::counters::{
    CounterRestartGap, CounterStateMachine, DEFAULT_IDLE_TTL_NS, DEFAULT_MAX_ENTRIES, ExpHistInput,
    ExplicitHistInput,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetricKindTag {
    Counter,
    UpDownCounter,
    Gauge,
}

impl MetricKindTag {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::UpDownCounter => "up_down_counter",
            Self::Gauge => "gauge",
        }
    }
}

/// Sender identity claims + kernel/path observed context before normalization.
#[derive(Clone, Debug, Default)]
pub struct RawSenderContext {
    pub project: Option<String>,
    pub service: String,
    pub env: String,
    pub version: String,
    pub process: String,
    pub container: String,
    pub namespace: String,
    pub pid: Option<u32>,
    pub tid: Option<u32>,
    pub kernel_verified_pid: bool,
    pub resource: BTreeMap<String, String>,
}

impl RawSenderContext {
    #[must_use]
    pub fn from_otlp_resource(attrs: BTreeMap<String, String>) -> Self {
        let project = attrs
            .get("microscope.project")
            .or_else(|| attrs.get("microscope.dev/project"))
            .cloned();
        let service = attrs.get("service.name").cloned().unwrap_or_default();
        let version = attrs.get("service.version").cloned().unwrap_or_default();
        let env = attrs
            .get("deployment.environment.name")
            .or_else(|| attrs.get("deployment.environment"))
            .cloned()
            .unwrap_or_default();
        let process = attrs
            .get("process.executable.name")
            .cloned()
            .unwrap_or_default();
        let container = attrs.get("container.name").cloned().unwrap_or_default();
        let namespace = attrs.get("k8s.namespace.name").cloned().unwrap_or_default();
        let pid = attrs.get("process.pid").and_then(|s| s.parse::<u32>().ok());
        Self {
            project,
            service,
            env,
            version,
            process,
            container,
            namespace,
            pid,
            tid: None,
            kernel_verified_pid: false,
            resource: attrs,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct RawLog {
    pub ts_ns: i64,
    pub observed_ts_ns: i64,
    pub trace_id: [u8; 16],
    pub span_id: u64,
    pub severity: u8,
    pub severity_text: String,
    pub event: String,
    pub body: String,
    pub scope: String,
    pub attrs: BTreeMap<String, String>,
    pub sender: RawSenderContext,
}

#[derive(Clone, Debug, Default)]
pub struct RawSpanEvent {
    pub ts_ns: i64,
    pub name: String,
    pub attrs: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default)]
pub struct RawSpanLink {
    pub trace_id: [u8; 16],
    pub span_id: u64,
    pub attrs: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default)]
pub struct RawSpan {
    pub ts_ns: i64,
    pub duration_ns: u64,
    pub trace_id: [u8; 16],
    pub span_id: u64,
    pub parent_span_id: u64,
    pub name: String,
    pub kind: u8,
    pub status: u8,
    pub status_message: String,
    pub scope: String,
    pub attrs: BTreeMap<String, String>,
    pub events: Vec<RawSpanEvent>,
    pub links: Vec<RawSpanLink>,
    pub sender: RawSenderContext,
}

#[derive(Clone, Debug)]
pub struct RawMetric {
    pub ts_ns: i64,
    pub start_ts_ns: i64,
    pub name: String,
    pub kind: MetricKindTag,
    pub unit: String,
    pub is_delta: bool,
    pub monotonic: bool,
    pub value: f64,
    pub labels: BTreeMap<String, String>,
    pub sender: RawSenderContext,
}

#[derive(Clone, Debug)]
pub struct RawHistogram {
    pub ts_ns: i64,
    pub start_ts_ns: i64,
    pub name: String,
    pub unit: String,
    pub is_delta: bool,
    pub count: u64,
    pub sum: f64,
    /// `i8::MIN` signals an explicit-bucket histogram; otherwise exponential scale.
    pub scale: i8,
    pub bounds: Vec<f64>,
    pub counts: Vec<u64>,
    pub zero_count: u64,
    pub positive_offset: i32,
    pub negative_offset: i32,
    pub negative_counts: Vec<u64>,
    pub labels: BTreeMap<String, String>,
    pub sender: RawSenderContext,
}

#[derive(Clone, Debug)]
pub enum TelemetryEvent {
    Log(RawLog),
    Span(RawSpan),
    Metric(RawMetric),
    Histogram(RawHistogram),
}

/// Snapshot of self-telemetry drop, truncation, redaction, and receiver states
/// surfaced in `microscope agent status`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TelemetryStatusSnapshot {
    pub receivers: BTreeMap<String, String>,
    pub drops: BTreeMap<String, u64>,
    #[serde(default)]
    pub refused: BTreeMap<String, u64>,
    pub truncations: BTreeMap<String, u64>,
    pub redactions: BTreeMap<String, u64>,
    pub counter_entries: usize,
    pub counter_evictions: u64,
}

/// Thread-safe self-metrics counters shared across all receivers and the normalizer.
#[derive(Debug, Default)]
pub struct TelemetryStats {
    inner: Mutex<StatsInner>,
}

#[derive(Debug, Default)]
struct StatsInner {
    receivers: BTreeMap<String, String>,
    drops: BTreeMap<(String, String), u64>,
    refused: BTreeMap<(String, String), u64>,
    truncations: BTreeMap<(String, String), u64>,
    redactions: BTreeMap<String, u64>,
    counter_entries: usize,
    counter_evictions: u64,
}

impl TelemetryStats {
    pub fn set_receiver_status(&self, name: &str, status: impl Into<String>) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.receivers.insert(name.to_owned(), status.into());
    }

    pub fn record_drop(&self, source: &str, reason: &str, n: u64) {
        if n == 0 {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = g
            .drops
            .entry((source.to_owned(), reason.to_owned()))
            .or_insert(0);
        *entry = entry.saturating_add(n);
        drop(g);
    }

    /// Records events refused with retryable backpressure (e.g. HTTP 503 / gRPC `UNAVAILABLE`).
    pub fn record_refused(&self, source: &str, reason: &str, n: u64) {
        if n == 0 {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = g
            .refused
            .entry((source.to_owned(), reason.to_owned()))
            .or_insert(0);
        *entry = entry.saturating_add(n);
        drop(g);
    }

    pub fn record_truncation(&self, source: &str, reason: &str, n: u64) {
        if n == 0 {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = g
            .truncations
            .entry((source.to_owned(), reason.to_owned()))
            .or_insert(0);
        *entry = entry.saturating_add(n);
        drop(g);
    }

    pub fn record_redaction(&self, rule: &str, n: u64) {
        if n == 0 {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = g.redactions.entry(rule.to_owned()).or_insert(0);
        *entry = entry.saturating_add(n);
        drop(g);
    }

    pub fn update_counter_state(&self, entries: usize, evictions: u64) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.counter_entries = entries;
        g.counter_evictions = evictions;
    }

    #[must_use]
    pub fn drops_for(&self, source: &str, reason: &str) -> u64 {
        let g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.drops
            .get(&(source.to_owned(), reason.to_owned()))
            .copied()
            .unwrap_or(0)
    }

    #[must_use]
    pub fn refused_for(&self, source: &str, reason: &str) -> u64 {
        let g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.refused
            .get(&(source.to_owned(), reason.to_owned()))
            .copied()
            .unwrap_or(0)
    }

    #[must_use]
    pub fn total_drops(&self) -> u64 {
        let g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.drops.values().copied().fold(0_u64, u64::saturating_add)
    }

    #[must_use]
    pub fn total_refused(&self) -> u64 {
        let g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.refused.values().copied().fold(0_u64, u64::saturating_add)
    }

    #[must_use]
    pub fn snapshot(&self) -> TelemetryStatusSnapshot {
        let g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let drops = g
            .drops
            .iter()
            .map(|((s, r), &v)| (format!("{s}.{r}"), v))
            .collect();
        let refused = g
            .refused
            .iter()
            .map(|((s, r), &v)| (format!("{s}.{r}"), v))
            .collect();
        let truncations = g
            .truncations
            .iter()
            .map(|((s, r), &v)| (format!("{s}.{r}"), v))
            .collect();
        TelemetryStatusSnapshot {
            receivers: g.receivers.clone(),
            drops,
            refused,
            truncations,
            redactions: g.redactions.clone(),
            counter_entries: g.counter_entries,
            counter_evictions: g.counter_evictions,
        }
    }
}

pub use super::identity::{
    ObservedPidContext, PidIdentityResolver, host_pid_match_is_consistent, resolve_sender_against,
};

/// One normalized per-project batch emitted at every chunk cut.
#[derive(Clone, Debug, Default)]
pub struct NormalizedBatch {
    pub project: Option<String>,
    pub logs: Option<LogsChunk>,
    pub traces: Option<TracesChunk>,
    pub metrics: Option<MetricsChunk>,
    pub restart_gap: Option<CounterRestartGap>,
}

impl NormalizedBatch {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.logs.as_ref().is_none_or(|c| c.records.is_empty())
            && self.traces.as_ref().is_none_or(|c| c.spans.is_empty())
            && self.metrics.as_ref().is_none_or(|c| {
                c.points.is_empty() && c.histograms.is_empty() && c.series.is_empty()
            })
            && self.restart_gap.is_none()
    }

    /// Total number of individual telemetry items (logs, spans, metric points, and histograms)
    /// carried by this batch.
    #[must_use]
    pub fn item_count(&self) -> u64 {
        let logs = self.logs.as_ref().map_or(0, |c| c.records.len() as u64);
        let spans = self.traces.as_ref().map_or(0, |c| c.spans.len() as u64);
        let metrics = self.metrics.as_ref().map_or(0, |c| {
            (c.points.len() as u64).saturating_add(c.histograms.len() as u64)
        });
        logs.saturating_add(spans).saturating_add(metrics)
    }

    /// Encodes this batch into one or more `USCOPEOB v2` multi-part posts,
    /// staying strictly under `max_post_bytes` (8 MiB).
    pub fn encode_posts(
        &self,
        org_id: u64,
        project_id: u64,
        agent_id: u64,
        created_at: i64,
        max_post_bytes: usize,
    ) -> anyhow::Result<Vec<Vec<u8>>> {
        let mut parts = Vec::new();
        if let Some(logs) = &self.logs
            && !logs.records.is_empty()
        {
            let secs = encode_logs_sections(logs, 0, DEFAULT_ZSTD_LEVEL)?;
            parts.push(MultipartPart {
                signal: Signal::Logs,
                starts_at: logs.meta.start_ns,
                ends_at: logs.meta.end_ns,
                sections: secs,
            });
        }
        if let Some(traces) = &self.traces
            && !traces.spans.is_empty()
        {
            let secs = encode_traces_sections(traces, 0, DEFAULT_ZSTD_LEVEL)?;
            parts.push(MultipartPart {
                signal: Signal::Traces,
                starts_at: traces.meta.start_ns,
                ends_at: traces.meta.end_ns,
                sections: secs,
            });
        }
        if let Some(metrics) = &self.metrics
            && (!metrics.points.is_empty() || !metrics.histograms.is_empty())
        {
            let secs = encode_metrics_sections(metrics, 0, DEFAULT_ZSTD_LEVEL)?;
            parts.push(MultipartPart {
                signal: Signal::Metrics,
                starts_at: metrics.meta.start_ns,
                ends_at: metrics.meta.end_ns,
                sections: secs,
            });
        }
        if parts.is_empty() {
            return Ok(Vec::new());
        }

        let combined = encode_multipart_post(org_id, project_id, agent_id, created_at, &parts)?;
        if combined.len() <= max_post_bytes {
            return Ok(vec![combined]);
        }

        // Split by signal part if combined post exceeds 8 MiB.
        let mut out = Vec::new();
        for part in parts {
            let single = encode_multipart_post(org_id, project_id, agent_id, created_at, &[part])?;
            anyhow::ensure!(
                single.len() <= max_post_bytes,
                "telemetry part exceeds post limit"
            );
            out.push(single);
        }
        Ok(out)
    }
}

/// Sink receiving normalized batches on each chunk cut (`SpoolSink` in agent,
/// `LocalDuckDbSink` in `microscope run`, or an in-memory `Vec` in tests).
pub trait TelemetrySink: Send {
    fn emit(&mut self, batch: NormalizedBatch) -> anyhow::Result<()>;
}

/// Configuration for `Normalizer`.
#[derive(Clone, Debug)]
pub struct NormalizerConfig {
    pub agent_id: u64,
    pub rules: Vec<SelectionRule>,
    pub remote_rules: Arc<RwLock<Vec<SelectionRule>>>,
    pub default_project: Option<String>,
    pub default_env: String,
    pub host_name: String,
    pub checkpoint_path: Option<PathBuf>,
    pub max_counter_entries: usize,
    pub idle_ttl_ns: i64,
    pub policy_version: u32,
}

impl Default for NormalizerConfig {
    fn default() -> Self {
        Self {
            agent_id: 0,
            rules: Vec::new(),
            remote_rules: Arc::default(),
            default_project: None,
            default_env: String::new(),
            host_name: String::new(),
            checkpoint_path: None,
            max_counter_entries: DEFAULT_MAX_ENTRIES,
            idle_ttl_ns: DEFAULT_IDLE_TTL_NS,
            policy_version: 1,
        }
    }
}

#[derive(Default)]
struct ProjectBuffer {
    logs: Vec<LogRecord>,
    spans: Vec<SpanRecord>,
    series: BTreeMap<u64, MetricSeriesRecord>,
    points: Vec<MetricPointRecord>,
    histograms: Vec<MetricHistogramRecord>,
    min_ns: Option<i64>,
    max_ns: Option<i64>,
}

impl ProjectBuffer {
    fn touch_ts(&mut self, ts_ns: i64) {
        self.min_ns = Some(self.min_ns.map_or(ts_ns, |m| m.min(ts_ns)));
        self.max_ns = Some(self.max_ns.map_or(ts_ns, |m| m.max(ts_ns)));
    }
}

/// Single-threaded telemetry normalizer converting raw receiver events into
/// scrubbed, identity-enriched, counter-diffed, bounded columnar batches.
pub struct Normalizer {
    cfg: NormalizerConfig,
    counters: CounterStateMachine,
    pending_gap: Option<CounterRestartGap>,
    sanitizer: Sanitizer,
    stats: Arc<TelemetryStats>,
    pid_resolver: Option<Arc<dyn PidIdentityResolver>>,
    buffers: BTreeMap<Option<String>, ProjectBuffer>,
    chunk_seq: u64,
}

impl Normalizer {
    #[must_use]
    pub fn new(
        cfg: NormalizerConfig,
        sanitizer: Sanitizer,
        stats: Arc<TelemetryStats>,
        pid_resolver: Option<Arc<dyn PidIdentityResolver>>,
        prior_run_existed: bool,
    ) -> Self {
        let now_ns = unix_now_ns();
        let (counters, pending_gap) = match &cfg.checkpoint_path {
            Some(path) => CounterStateMachine::load_checkpoint(
                path,
                now_ns,
                cfg.max_counter_entries,
                cfg.idle_ttl_ns,
                prior_run_existed,
            ),
            None => (
                CounterStateMachine::new(now_ns, cfg.max_counter_entries, cfg.idle_ttl_ns),
                None,
            ),
        };
        Self {
            cfg,
            counters,
            pending_gap,
            sanitizer,
            stats,
            pid_resolver,
            buffers: BTreeMap::new(),
            chunk_seq: 1,
        }
    }

    pub fn set_sanitizer(&mut self, sanitizer: Sanitizer, policy_version: u32) {
        self.sanitizer = sanitizer;
        self.cfg.policy_version = policy_version;
    }

    pub fn save_checkpoint(&self, clean_shutdown: bool) -> std::io::Result<()> {
        if let Some(path) = &self.cfg.checkpoint_path {
            self.counters
                .save_checkpoint(path, unix_now_ns(), clean_shutdown)?;
        }
        Ok(())
    }

    /// Processes a single `TelemetryEvent` into the current per-project buffer.
    #[allow(clippy::too_many_lines)]
    pub fn ingest(&mut self, mut ev: TelemetryEvent) {
        let (sender, signal) = match &mut ev {
            TelemetryEvent::Log(r) => (&mut r.sender, SignalSet::LOGS),
            TelemetryEvent::Span(r) => (&mut r.sender, SignalSet::TRACES),
            TelemetryEvent::Metric(r) => (&mut r.sender, SignalSet::METRICS),
            TelemetryEvent::Histogram(r) => (&mut r.sender, SignalSet::METRICS),
        };
        self.enrich_identity(sender);
        if !self.route(sender, signal) {
            return;
        }
        let project = sender.project.take();
        match ev {
            TelemetryEvent::Log(raw) => {
                let (body, body_trunc) = truncate_utf8(&raw.body, MAX_LOG_BODY_BYTES);
                if body_trunc {
                    self.stats.record_truncation("normalizer", "log_body", 1);
                }
                let (attrs, attr_trunc) = cap_attrs(raw.attrs);
                if attr_trunc > 0 {
                    self.stats
                        .record_truncation("normalizer", "log_attrs", attr_trunc);
                }
                let (resource, res_trunc) = cap_attrs(raw.sender.resource);
                if res_trunc > 0 {
                    self.stats
                        .record_truncation("normalizer", "log_resource", res_trunc);
                }
                let rec = LogRecord {
                    ts_ns: raw.ts_ns,
                    observed_ts_ns: raw.observed_ts_ns,
                    trace_id: raw.trace_id,
                    span_id: raw.span_id,
                    pid: raw.sender.pid.unwrap_or(0),
                    tid: raw.sender.tid.unwrap_or(0),
                    severity: raw.severity,
                    severity_text: raw.severity_text,
                    event: raw.event,
                    body,
                    service: raw.sender.service,
                    env: self.resolve_env(&raw.sender.env),
                    version: raw.sender.version,
                    process: raw.sender.process,
                    container: raw.sender.container,
                    namespace: raw.sender.namespace,
                    scope: raw.scope,
                    resource,
                    attrs,
                };
                let buf = self.buffers.entry(project).or_default();
                buf.touch_ts(rec.ts_ns);
                buf.logs.push(rec);
            }
            TelemetryEvent::Span(raw) => {
                let (attrs, attr_trunc) = cap_attrs(raw.attrs);
                if attr_trunc > 0 {
                    self.stats
                        .record_truncation("normalizer", "span_attrs", attr_trunc);
                }
                let (resource, _) = cap_attrs(raw.sender.resource);
                let events = raw
                    .events
                    .into_iter()
                    .map(|e| SpanEventRecord {
                        ts_ns: e.ts_ns,
                        name: e.name,
                        attrs: cap_attrs(e.attrs).0,
                    })
                    .collect();
                let links = raw
                    .links
                    .into_iter()
                    .map(|l| SpanLinkRecord {
                        trace_id: l.trace_id,
                        span_id: l.span_id,
                        attrs: cap_attrs(l.attrs).0,
                    })
                    .collect();
                let rec = SpanRecord {
                    ts_ns: raw.ts_ns,
                    duration_ns: raw.duration_ns,
                    trace_id: raw.trace_id,
                    span_id: raw.span_id,
                    parent_span_id: raw.parent_span_id,
                    pid: raw.sender.pid.unwrap_or(0),
                    tid: raw.sender.tid.unwrap_or(0),
                    name: raw.name,
                    kind: raw.kind,
                    status: raw.status,
                    status_message: raw.status_message,
                    service: raw.sender.service,
                    env: self.resolve_env(&raw.sender.env),
                    version: raw.sender.version,
                    process: raw.sender.process,
                    container: raw.sender.container,
                    namespace: raw.sender.namespace,
                    scope: raw.scope,
                    resource,
                    attrs,
                    events,
                    links,
                };
                let buf = self.buffers.entry(project).or_default();
                buf.touch_ts(rec.ts_ns);
                buf.spans.push(rec);
            }
            TelemetryEvent::Metric(raw) => {
                let (attrs, attr_trunc) = cap_attrs(raw.labels);
                if attr_trunc > 0 {
                    self.stats
                        .record_truncation("normalizer", "metric_labels", attr_trunc);
                }
                let (resource, _) = cap_attrs(raw.sender.resource);
                let env = self.resolve_env(&raw.sender.env);
                let mut series_rec = MetricSeriesRecord {
                    series: 0,
                    metric: raw.name.clone(),
                    service: raw.sender.service,
                    env,
                    version: raw.sender.version,
                    process: raw.sender.process,
                    container: raw.sender.container,
                    namespace: raw.sender.namespace,
                    kind: raw.kind.as_str().to_owned(),
                    unit: raw.unit,
                    temporality: if raw.is_delta { 1 } else { 2 },
                    monotonic: raw.monotonic,
                    bounds: Vec::new(),
                    resource,
                    attrs,
                };
                let series_id = compute_series_hash(
                    &series_rec.metric,
                    &series_rec.service,
                    &series_rec.env,
                    &series_rec.version,
                    self.cfg.agent_id,
                    0,
                    &series_rec.kind,
                    &series_rec.bounds,
                    &series_rec.resource,
                    &series_rec.attrs,
                );
                series_rec.series = series_id;

                let (value, increase) = match raw.kind {
                    MetricKindTag::Counter => {
                        let out = if raw.is_delta {
                            self.counters
                                .observe_delta_counter(series_id, raw.ts_ns, raw.value)
                        } else {
                            self.counters.observe_cumulative_counter(
                                series_id,
                                raw.ts_ns,
                                raw.value,
                                raw.start_ts_ns,
                            )
                        };
                        (out.value, out.increase)
                    }
                    MetricKindTag::UpDownCounter | MetricKindTag::Gauge => (raw.value, 0.0),
                };

                let buf = self.buffers.entry(project).or_default();
                buf.touch_ts(raw.ts_ns);
                buf.series.entry(series_id).or_insert(series_rec);
                buf.points.push(MetricPointRecord {
                    series: series_id,
                    metric: raw.name,
                    ts_ms: raw.ts_ns.div_euclid(1_000_000),
                    value,
                    increase,
                });
            }
            TelemetryEvent::Histogram(raw) => {
                let (attrs, attr_trunc) = cap_attrs(raw.labels);
                if attr_trunc > 0 {
                    self.stats
                        .record_truncation("normalizer", "histogram_labels", attr_trunc);
                }
                let (resource, _) = cap_attrs(raw.sender.resource);
                let env = self.resolve_env(&raw.sender.env);
                let mut series_rec = MetricSeriesRecord {
                    series: 0,
                    metric: raw.name.clone(),
                    service: raw.sender.service,
                    env,
                    version: raw.sender.version,
                    process: raw.sender.process,
                    container: raw.sender.container,
                    namespace: raw.sender.namespace,
                    kind: "histogram".to_owned(),
                    unit: raw.unit,
                    temporality: if raw.is_delta { 1 } else { 2 },
                    monotonic: true,
                    bounds: raw.bounds.clone(),
                    resource,
                    attrs,
                };
                let series_id = compute_series_hash(
                    &series_rec.metric,
                    &series_rec.service,
                    &series_rec.env,
                    &series_rec.version,
                    self.cfg.agent_id,
                    0,
                    &series_rec.kind,
                    &series_rec.bounds,
                    &series_rec.resource,
                    &series_rec.attrs,
                );
                series_rec.series = series_id;

                let hist_rec = if raw.scale == i8::MIN {
                    let out = self
                        .counters
                        .observe_explicit_histogram(&ExplicitHistInput {
                            series_id,
                            ts_ns: raw.ts_ns,
                            start_ts_ns: raw.start_ts_ns,
                            is_delta: raw.is_delta,
                            count: raw.count,
                            sum: raw.sum,
                            counts: &raw.counts,
                        });
                    MetricHistogramRecord {
                        series: series_id,
                        metric: raw.name,
                        ts_ms: raw.ts_ns.div_euclid(1_000_000),
                        count_increase: out.count_increase,
                        sum_increase: out.sum_increase,
                        scale: i8::MIN,
                        bounds: raw.bounds,
                        counts_increase: out.counts_increase,
                        zero_count_increase: 0,
                        positive_offset: 0,
                        negative_offset: 0,
                        negative_counts_increase: Vec::new(),
                    }
                } else {
                    let out = self.counters.observe_exp_histogram(&ExpHistInput {
                        series_id,
                        ts_ns: raw.ts_ns,
                        start_ts_ns: raw.start_ts_ns,
                        is_delta: raw.is_delta,
                        scale: raw.scale,
                        count: raw.count,
                        sum: raw.sum,
                        zero_count: raw.zero_count,
                        positive_offset: raw.positive_offset,
                        positive_counts: &raw.counts,
                        negative_offset: raw.negative_offset,
                        negative_counts: &raw.negative_counts,
                    });
                    MetricHistogramRecord {
                        series: series_id,
                        metric: raw.name,
                        ts_ms: raw.ts_ns.div_euclid(1_000_000),
                        count_increase: out.count_increase,
                        sum_increase: out.sum_increase,
                        scale: out.scale,
                        bounds: Vec::new(),
                        counts_increase: out.positive_counts_increase,
                        zero_count_increase: out.zero_count_increase,
                        positive_offset: out.positive_offset,
                        negative_offset: out.negative_offset,
                        negative_counts_increase: out.negative_counts_increase,
                    }
                };

                let buf = self.buffers.entry(project).or_default();
                buf.touch_ts(raw.ts_ns);
                buf.series.entry(series_id).or_insert(series_rec);
                buf.histograms.push(hist_rec);
            }
        }
    }

    /// Cuts and drains all buffered per-project chunks, emitting self-metrics
    /// (`microscope.agent.*`) and updating counter TTL eviction.
    pub fn cut_batches(&mut self, now_ns: i64) -> Vec<NormalizedBatch> {
        self.counters.evict_idle(now_ns);
        self.stats
            .update_counter_state(self.counters.len(), self.counters.evictions());
        self.emit_self_metrics(now_ns);

        let drained = std::mem::take(&mut self.buffers);
        let mut out = Vec::with_capacity(drained.len());
        let mut restart_gap = self.pending_gap.take();

        for (project, buf) in drained {
            let start_ns = buf.min_ns.unwrap_or(now_ns);
            let end_ns = buf.max_ns.unwrap_or(now_ns).max(start_ns);
            let seq = self.chunk_seq;
            self.chunk_seq = self.chunk_seq.saturating_add(1);
            let meta = TelemetryMeta {
                agent: self.cfg.agent_id,
                number: seq,
                start_ns,
                end_ns,
                policy: u64::from(self.cfg.policy_version),
                rules: "default".to_owned(),
                sanitizer_counts: Vec::new(),
            };

            let logs = (!buf.logs.is_empty()).then(|| {
                let mut chunk = LogsChunk {
                    meta: meta.clone(),
                    records: buf.logs,
                };
                sanitize_logs_chunk(&mut chunk, &self.sanitizer);
                self.record_sanitizer_rows(&chunk.meta.sanitizer_counts);
                chunk
            });
            let traces = (!buf.spans.is_empty()).then(|| {
                let mut chunk = TracesChunk {
                    meta: meta.clone(),
                    spans: buf.spans,
                };
                sanitize_traces_chunk(&mut chunk, &self.sanitizer);
                self.record_sanitizer_rows(&chunk.meta.sanitizer_counts);
                chunk
            });
            let metrics = (!buf.points.is_empty() || !buf.histograms.is_empty()).then(|| {
                let mut chunk = MetricsChunk {
                    meta,
                    series: buf.series.into_values().collect(),
                    points: buf.points,
                    histograms: buf.histograms,
                };
                sanitize_metrics_chunk(&mut chunk, &self.sanitizer);
                self.record_sanitizer_rows(&chunk.meta.sanitizer_counts);
                chunk
            });
            let batch = NormalizedBatch {
                project,
                logs,
                traces,
                metrics,
                restart_gap: restart_gap.take(),
            };
            if !batch.is_empty() {
                out.push(batch);
            }
        }
        if let Some(gap) = restart_gap {
            out.push(NormalizedBatch {
                project: self.cfg.default_project.clone(),
                restart_gap: Some(gap),
                ..NormalizedBatch::default()
            });
        }
        out
    }

    #[allow(clippy::cast_precision_loss)]
    fn emit_self_metrics(&mut self, now_ns: i64) {
        let snap = self.stats.snapshot();
        if snap.drops.is_empty()
            && snap.refused.is_empty()
            && snap.truncations.is_empty()
            && snap.redactions.is_empty()
        {
            return;
        }
        let default_project = self.cfg.default_project.clone();
        let mut self_events = Vec::new();
        let mut push_gauge = |name: &str, label_k: &str, label_v: String, val: u64| {
            let mut labels = BTreeMap::new();
            labels.insert(label_k.to_owned(), label_v);
            self_events.push(RawMetric {
                ts_ns: now_ns,
                start_ts_ns: 0,
                name: name.to_owned(),
                kind: MetricKindTag::Gauge,
                unit: "1".to_owned(),
                is_delta: false,
                monotonic: false,
                value: val as f64,
                labels,
                sender: RawSenderContext {
                    project: default_project.clone(),
                    service: "microscope-agent".to_owned(),
                    ..RawSenderContext::default()
                },
            });
        };
        for (key, val) in snap.drops {
            push_gauge("microscope.agent.drops", "reason", key, val);
        }
        for (key, val) in snap.refused {
            push_gauge("microscope.agent.refused", "reason", key, val);
        }
        for (key, val) in snap.truncations {
            push_gauge("microscope.agent.truncations", "reason", key, val);
        }
        for (rule, val) in snap.redactions {
            push_gauge("microscope.agent.redactions", "rule", rule, val);
        }
        for m in self_events {
            self.ingest(TelemetryEvent::Metric(m));
        }
    }

    fn enrich_identity(&self, sender: &mut RawSenderContext) {
        if let Some(resolver) = &self.pid_resolver
            && let Some(obs) = resolver.resolve_sender(sender)
        {
            if let Some(host_pid) = obs.host_pid {
                sender.pid = Some(host_pid);
            }
            let obs_process = obs
                .executable_name
                .filter(|s| !s.is_empty())
                .unwrap_or(obs.process);
            // Kernel-verified PID (e.g. UDS SCM_CREDENTIALS) overrides conflicting sender claims.
            if sender.kernel_verified_pid {
                if !obs_process.is_empty() {
                    sender.process = obs_process;
                }
                if !obs.container.is_empty() {
                    sender.container = obs.container;
                }
                if !obs.namespace.is_empty() {
                    sender.namespace = obs.namespace;
                }
                if sender.service.is_empty() && !obs.service.is_empty() {
                    sender.service = obs.service;
                }
                if sender.project.is_none() && obs.project.is_some() {
                    sender.project = obs.project;
                }
            } else {
                if sender.process.is_empty() {
                    sender.process = obs_process;
                }
                if sender.container.is_empty() {
                    sender.container = obs.container;
                }
                if sender.namespace.is_empty() {
                    sender.namespace = obs.namespace;
                }
                if sender.service.is_empty() {
                    sender.service = obs.service;
                }
                if sender.project.is_none() {
                    sender.project = obs.project;
                }
            }
            if let Some(pod) = obs.pod {
                sender
                    .resource
                    .entry("k8s.pod.name".to_owned())
                    .or_insert(pod);
            }
            if let Some(pod_uid) = obs.pod_uid {
                sender
                    .resource
                    .entry("k8s.pod.uid".to_owned())
                    .or_insert(pod_uid);
            }
            if let Some(container_id) = obs.container_id {
                sender
                    .resource
                    .entry("container.id".to_owned())
                    .or_insert(container_id);
            }
        }
    }

    fn route(&self, sender: &mut RawSenderContext, signal: u8) -> bool {
        sender.project = sender
            .project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let remote = self
            .cfg
            .remote_rules
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if !self.cfg.rules.is_empty() || !remote.is_empty() {
            let meta = ProcessMetadata {
                comm: sender.process.clone(),
                container_name: (!sender.container.is_empty()).then(|| sender.container.clone()),
                container_image: sender.resource.get("container.image.name").cloned(),
                systemd_unit: sender.resource.get("systemd.unit").cloned(),
                ..Default::default()
            };
            let mut matched = false;
            for rule in self.cfg.rules.iter().chain(remote.iter()) {
                if !rule_matches(rule, &meta, signal) {
                    continue;
                }
                if rule.action == RuleAction::Exclude {
                    return false;
                }
                if !matched {
                    sender.project = sender.project.take().or_else(|| rule.project.clone());
                    if sender.service.is_empty()
                        && let Some(service) = &rule.service
                    {
                        sender.service.clone_from(service);
                    }
                    matched = true;
                }
            }
        }
        drop(remote);
        if sender.service.is_empty() {
            if sender.container.is_empty() {
                sender.service.clone_from(&sender.process);
            } else {
                sender.service.clone_from(&sender.container);
            }
        }
        if sender.project.is_none() {
            sender.project.clone_from(&self.cfg.default_project);
        }
        // Ingest reads the project hint from resources, including after attribute capping.
        sender.resource.remove("microscope.project");
        if let Some(project) = &sender.project {
            while sender.resource.len() >= MAX_ATTRS_PER_RECORD {
                sender.resource.pop_last();
                self.stats.record_truncation("normalizer", "resource", 1);
            }
            sender
                .resource
                .insert("microscope.project".to_owned(), project.clone());
        }
        true
    }

    fn resolve_env(&self, sender_env: &str) -> String {
        if sender_env.is_empty() {
            self.cfg.default_env.clone()
        } else {
            sender_env.to_owned()
        }
    }

    fn record_sanitizer_rows(&self, rows: &[microscope_data::object::SanitizerCountRow]) {
        for r in rows {
            self.stats.record_redaction(&r.rule, r.fired);
        }
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s.to_owned(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (s[..end].to_owned(), true)
}

fn cap_attrs(attrs: BTreeMap<String, String>) -> (BTreeMap<String, String>, u64) {
    let mut out = BTreeMap::new();
    let mut truncated = 0_u64;
    for (k, v) in attrs {
        if out.len() >= MAX_ATTRS_PER_RECORD {
            truncated = truncated.saturating_add(1);
            continue;
        }
        let (val, was_trunc) = truncate_utf8(&v, MAX_ATTR_VALUE_BYTES);
        if was_trunc {
            truncated = truncated.saturating_add(1);
        }
        out.insert(k, val);
    }
    (out, truncated)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockResolver;
    impl PidIdentityResolver for MockResolver {
        fn resolve_pid(&self, pid: u32) -> Option<ObservedPidContext> {
            (pid == 42).then(|| ObservedPidContext {
                host_pid: Some(42),
                process: "real-proc".into(),
                service: "real-svc".into(),
                project: Some("prod-proj".into()),
                container: "real-ctr".into(),
                namespace: "real-ns".into(),
                pod: Some("real-pod-0".into()),
                ..ObservedPidContext::default()
            })
        }
    }

    struct SliceResolver(Vec<ObservedPidContext>);
    impl PidIdentityResolver for SliceResolver {
        fn resolve_pid(&self, pid: u32) -> Option<ObservedPidContext> {
            self.0.iter().find(|obs| obs.host_pid == Some(pid)).cloned()
        }

        fn resolve_sender(&self, sender: &RawSenderContext) -> Option<ObservedPidContext> {
            resolve_sender_against(sender, &self.0)
        }
    }

    #[test]
    fn excludes_only_matching_signals_and_prefers_explicit_projects() {
        let rule = SelectionRule {
            kind: microscope_cloud_wire::select::RuleKind::Process,
            pattern: "checkout*".into(),
            action: RuleAction::Record,
            project: Some("orders".into()),
            service: Some("api".into()),
            signals: SignalSet::ALL,
        };
        let cfg = NormalizerConfig {
            default_project: Some("default".into()),
            rules: vec![rule.clone()],
            ..Default::default()
        };
        let remote = Arc::clone(&cfg.remote_rules);
        let norm = Normalizer::new(
            cfg,
            Sanitizer::new(
                &microscope_data::sanitize::Builtin::DEFAULT,
                Vec::new(),
                microscope_data::sanitize::HashKey::new(b"test-key"),
            ),
            Arc::default(),
            None,
            false,
        );
        let mut sender = RawSenderContext {
            process: "checkout-worker".into(),
            ..Default::default()
        };
        norm.enrich_identity(&mut sender);
        assert!(norm.route(&mut sender, SignalSet::LOGS));
        assert_eq!(sender.service, "api");
        assert_eq!(sender.resource["microscope.project"], "orders");
        remote.write().unwrap().push(SelectionRule {
            action: RuleAction::Exclude,
            signals: SignalSet::parse_list(&["logs".into()]).unwrap(),
            ..rule
        });
        sender.project = Some("explicit".into());
        assert!(!norm.route(&mut sender, SignalSet::LOGS));
        assert!(norm.route(&mut sender, SignalSet::METRICS));
        assert_eq!(sender.resource["microscope.project"], "explicit");
    }

    #[test]
    fn normalizer_enforces_limits_scrubs_secrets_and_overrides_kernel_verified_pid() {
        let stats = Arc::new(TelemetryStats::default());
        let mut norm = Normalizer::new(
            NormalizerConfig {
                agent_id: 7,
                default_project: Some("infra".into()),
                default_env: "prod".into(),
                ..NormalizerConfig::default()
            },
            Sanitizer::new(
                &microscope_data::sanitize::Builtin::DEFAULT,
                Vec::new(),
                microscope_data::sanitize::HashKey::new(b"test-key"),
            ),
            Arc::clone(&stats),
            Some(Arc::new(MockResolver)),
            false,
        );

        let big_body = format!(
            "token=ghp_1234567890abcdef1234567890abcdef1234 {}",
            "x".repeat(MAX_LOG_BODY_BYTES + 100)
        );
        let mut attrs = BTreeMap::new();
        attrs.insert(
            "http.request.header.authorization".into(),
            "Bearer supersecret".into(),
        );
        for i in 0..140 {
            attrs.insert(format!("k{i:03}"), "v".into());
        }

        norm.ingest(TelemetryEvent::Log(RawLog {
            ts_ns: 1_700_000_000_000_000_000,
            observed_ts_ns: 1_700_000_000_000_000_000,
            severity: 17,
            body: big_body,
            attrs,
            sender: RawSenderContext {
                process: "spoofed-proc".into(),
                container: "spoofed-ctr".into(),
                pid: Some(42),
                kernel_verified_pid: true,
                ..RawSenderContext::default()
            },
            ..RawLog::default()
        }));

        let batches = norm.cut_batches(1_700_000_005_000_000_000);
        let prod = batches
            .iter()
            .find(|b| b.project.as_deref() == Some("prod-proj"))
            .unwrap();
        let rec = &prod.logs.as_ref().unwrap().records[0];
        assert!(rec.body.len() <= MAX_LOG_BODY_BYTES);
        assert!(
            !rec.body
                .contains("ghp_1234567890abcdef1234567890abcdef1234")
        );
        assert_eq!(rec.attrs.len(), MAX_ATTRS_PER_RECORD);
        assert_eq!(
            rec.attrs
                .get("http.request.header.authorization")
                .map(String::as_str),
            Some("[redacted]")
        );
        // Kernel-verified PID overrode spoofed process & container!
        assert_eq!(rec.process, "real-proc");
        assert_eq!(rec.container, "real-ctr");
        assert_eq!(rec.namespace, "real-ns");
        assert_eq!(
            rec.resource.get("k8s.pod.name").map(String::as_str),
            Some("real-pod-0")
        );

        let snap = stats.snapshot();
        assert!(
            snap.truncations
                .get("normalizer.log_body")
                .copied()
                .unwrap_or(0)
                >= 1
        );
        assert!(
            snap.truncations
                .get("normalizer.log_attrs")
                .copied()
                .unwrap_or(0)
                >= 13
        );
        assert!(!snap.redactions.is_empty());
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "exercises container.id, corroborated nspid, and ambiguous collision routing in one normalizer"
    )]
    fn normalizer_routes_container_spans_and_logs_without_host_pid_collision() {
        let cid_a = "1111111111111111111111111111111111111111111111111111111111111111";
        let cid_b = "2222222222222222222222222222222222222222222222222222222222222222";
        let cid_c = "3333333333333333333333333333333333333333333333333333333333333333";
        let resolver = Arc::new(SliceResolver(vec![
            ObservedPidContext {
                host_pid: Some(1),
                process: "systemd".into(),
                executable_name: Some("systemd".into()),
                command_args: vec!["/sbin/init".into()],
                service: "systemd".into(),
                project: Some("host-infra".into()),
                ..ObservedPidContext::default()
            },
            ObservedPidContext {
                host_pid: Some(8),
                process: "kworker".into(),
                executable_name: Some("kworker".into()),
                command_args: vec!["kworker".into()],
                service: "kworker".into(),
                project: Some("host-infra".into()),
                ..ObservedPidContext::default()
            },
            ObservedPidContext {
                host_pid: Some(48_001),
                ns_pid: Some(1),
                process: "MainThread".into(),
                executable_name: Some("node".into()),
                command_args: vec!["node".into(), "server.cjs".into()],
                service: "orders-api".into(),
                project: Some("proj-orders".into()),
                container_id: Some(cid_a.into()),
                container: "orders".into(),
                ..ObservedPidContext::default()
            },
            ObservedPidContext {
                host_pid: Some(48_008),
                ns_pid: Some(8),
                process: "MainThread".into(),
                executable_name: Some("node".into()),
                command_args: vec![
                    "node".into(),
                    "--require".into(),
                    "./otel.cjs".into(),
                    "server.cjs".into(),
                ],
                service: "in-docker".into(),
                project: Some("proj-services".into()),
                container_id: Some(cid_b.into()),
                container: "fastify-svc".into(),
                ..ObservedPidContext::default()
            },
            ObservedPidContext {
                host_pid: Some(48_002),
                ns_pid: Some(1),
                process: "MainThread".into(),
                executable_name: Some("node".into()),
                command_args: vec!["node".into(), "server.cjs".into()],
                service: "orders-api".into(),
                project: Some("proj-other".into()),
                container_id: Some(cid_c.into()),
                container: "orders-other".into(),
                ..ObservedPidContext::default()
            },
        ]));

        let mut norm = Normalizer::new(
            NormalizerConfig {
                agent_id: 9,
                default_project: None,
                ..NormalizerConfig::default()
            },
            Sanitizer::new(
                &microscope_data::sanitize::Builtin::DEFAULT,
                Vec::new(),
                microscope_data::sanitize::HashKey::new(b"test-key"),
            ),
            Arc::default(),
            Some(resolver),
            false,
        );

        // 1. Container sender WITH container.id + process.pid=1 -> proj-orders, host PID 48001.
        let mut attrs_with_cid = BTreeMap::new();
        attrs_with_cid.insert("container.id".into(), cid_a.into());
        attrs_with_cid.insert("process.pid".into(), "1".into());
        attrs_with_cid.insert("service.name".into(), "orders-api".into());
        norm.ingest(TelemetryEvent::Span(RawSpan {
            ts_ns: 1_700_000_000_000_000_000,
            name: "with-cid".into(),
            sender: RawSenderContext::from_otlp_resource(attrs_with_cid),
            ..RawSpan::default()
        }));

        // 2. Container sender WITHOUT container.id (docker --network host + fastify/otel.cjs)
        //    with process.pid=8 -> proj-services, host PID 48008 (not host PID 8).
        let mut attrs_no_cid = BTreeMap::new();
        attrs_no_cid.insert("process.pid".into(), "8".into());
        attrs_no_cid.insert("service.name".into(), "orders-api".into());
        attrs_no_cid.insert("process.executable.name".into(), "node".into());
        attrs_no_cid.insert(
            "process.command_args".into(),
            r#"["/usr/local/bin/node","/app/server.cjs"]"#.into(),
        );
        norm.ingest(TelemetryEvent::Log(RawLog {
            ts_ns: 1_700_000_000_000_000_000,
            observed_ts_ns: 1_700_000_000_000_000_000,
            body: "fastify-log".into(),
            sender: RawSenderContext::from_otlp_resource(attrs_no_cid),
            ..RawLog::default()
        }));

        // 3. Ambiguous sender WITHOUT container.id with process.pid=1 matching two containers
        //    in proj-orders and proj-other -> refuses to guess, stays unassigned (project None).
        let mut attrs_ambig = BTreeMap::new();
        attrs_ambig.insert("process.pid".into(), "1".into());
        attrs_ambig.insert("service.name".into(), "orders-api".into());
        attrs_ambig.insert("process.executable.name".into(), "node".into());
        attrs_ambig.insert(
            "process.command_args".into(),
            r#"["/usr/local/bin/node","/app/server.cjs"]"#.into(),
        );
        norm.ingest(TelemetryEvent::Span(RawSpan {
            ts_ns: 1_700_000_000_000_000_000,
            name: "ambiguous".into(),
            sender: RawSenderContext::from_otlp_resource(attrs_ambig),
            ..RawSpan::default()
        }));

        let batches = norm.cut_batches(1_700_000_005_000_000_000);
        assert!(
            batches
                .iter()
                .all(|b| b.project.as_deref() != Some("host-infra")),
            "container telemetry must never misattribute to host PID 1 or 8"
        );

        let orders = batches
            .iter()
            .find(|b| b.project.as_deref() == Some("proj-orders"))
            .expect("proj-orders batch");
        let orders_spans = &orders.traces.as_ref().expect("spans").spans;
        assert_eq!(orders_spans.len(), 1);
        assert_eq!(orders_spans[0].name, "with-cid");
        assert_eq!(orders_spans[0].pid, 48_001);
        assert_eq!(
            orders_spans[0]
                .resource
                .get("microscope.project")
                .map(String::as_str),
            Some("proj-orders")
        );

        let services = batches
            .iter()
            .find(|b| b.project.as_deref() == Some("proj-services"))
            .expect("proj-services batch");
        let svc_logs = &services.logs.as_ref().expect("logs").records;
        assert_eq!(svc_logs.len(), 1);
        assert_eq!(svc_logs[0].body, "fastify-log");
        assert_eq!(svc_logs[0].pid, 48_008);
        assert_eq!(
            svc_logs[0].resource.get("container.id").map(String::as_str),
            Some(cid_b)
        );

        let unassigned = batches
            .iter()
            .find(|b| b.project.is_none())
            .expect("unassigned batch for ambiguous collision");
        let ambig_spans = &unassigned.traces.as_ref().expect("ambig spans").spans;
        assert_eq!(ambig_spans.len(), 1);
        assert_eq!(ambig_spans[0].name, "ambiguous");
    }
}
