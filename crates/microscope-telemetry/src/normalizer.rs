//! Telemetry normalizer: identity enrichment, counter/histogram increase state
//! machine, hard record limits, scrubbing, self-metrics, and decoupled 5-second
//! chunk cutting into a `TelemetrySink`.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex, PoisonError, RwLock,
        atomic::{AtomicU64, Ordering},
    },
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

static NEXT_RESOURCE_BATCH_ID: AtomicU64 = AtomicU64::new(1);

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
    /// Non-zero identifier shared by all events decoded from the same OTLP
    /// `Resource` batch so identity resolution and routing execute once per batch.
    pub resource_batch_id: u64,
    /// Peer TCP socket address of the OTLP HTTP/gRPC client when available.
    pub peer_addr: Option<std::net::SocketAddr>,
    /// Local TCP port of the OTLP HTTP/gRPC receiver that accepted the connection.
    pub local_port: Option<u16>,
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
        let resource_batch_id = NEXT_RESOURCE_BATCH_ID.fetch_add(1, Ordering::Relaxed);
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
            resource_batch_id,
            peer_addr: None,
            local_port: None,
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

/// Hard cap on distinct keys stored in each [`TelemetryStatusSnapshot`] map so
/// high-cardinality source/reason labels cannot cause unbounded status growth.
pub const MAX_STATUS_MAP_KEYS: usize = 128;
const STATUS_OVERFLOW_KEY: &str = "_overflow";

/// Explicit availability for self-telemetry status metrics so missing or
/// unreachable readings render as `"unavailable"`, never `"0"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "value", rename_all = "lowercase")]
pub enum MetricAvailability<T> {
    Available(T),
    Unavailable,
}

impl<T> MetricAvailability<T> {
    #[must_use]
    pub fn from_option(opt: Option<T>) -> Self {
        opt.map_or(Self::Unavailable, Self::Available)
    }

    #[must_use]
    pub const fn value(&self) -> Option<&T> {
        match self {
            Self::Available(v) => Some(v),
            Self::Unavailable => None,
        }
    }
}

/// Formats an optional telemetry status counter, rendering `None` as
/// `"unavailable"` rather than `"0"`.
#[must_use]
pub fn format_optional_metric(value: Option<u64>) -> String {
    value.map_or_else(|| "unavailable".to_owned(), |v| v.to_string())
}

/// Formats a [`MetricAvailability<u64>`], rendering `Unavailable` as `"unavailable"`.
#[must_use]
pub fn format_metric_availability(value: MetricAvailability<u64>) -> String {
    format_optional_metric(value.value().copied())
}

/// Formats receiver freshness relative to `now_ns`, rendering `None` as `"unavailable"`.
#[must_use]
pub fn format_freshness_ns(last_accepted_ns: Option<i64>, now_ns: i64) -> String {
    let Some(ts) = last_accepted_ns else {
        return "unavailable".to_owned();
    };
    let age_ns = now_ns.saturating_sub(ts).max(0);
    if age_ns < 1_000_000 {
        "<1ms".to_owned()
    } else if age_ns < 1_000_000_000 {
        format!("{}ms", age_ns / 1_000_000)
    } else {
        format!("{}s", age_ns / 1_000_000_000)
    }
}

fn bounded_add_pair(map: &mut BTreeMap<(String, String), u64>, source: &str, reason: &str, n: u64) {
    let key = (source.to_owned(), reason.to_owned());
    let target = if map.contains_key(&key) || map.len() + 1 < MAX_STATUS_MAP_KEYS {
        key
    } else {
        (
            STATUS_OVERFLOW_KEY.to_owned(),
            STATUS_OVERFLOW_KEY.to_owned(),
        )
    };
    let entry = map.entry(target).or_insert(0);
    *entry = entry.saturating_add(n);
}

fn bounded_key(map_len: usize, contains: bool, key: &str) -> String {
    if contains || map_len + 1 < MAX_STATUS_MAP_KEYS {
        key.to_owned()
    } else {
        STATUS_OVERFLOW_KEY.to_owned()
    }
}

fn bounded_add_single(map: &mut BTreeMap<String, u64>, key: &str, n: u64) {
    let target = bounded_key(map.len(), map.contains_key(key), key);
    let entry = map.entry(target).or_insert(0);
    *entry = entry.saturating_add(n);
}

fn bounded_insert_string(map: &mut BTreeMap<String, String>, key: &str, value: String) {
    let target = bounded_key(map.len(), map.contains_key(key), key);
    map.insert(target, value);
}

fn bounded_max_ts(map: &mut BTreeMap<String, i64>, key: &str, ts_ns: i64) {
    let target = bounded_key(map.len(), map.contains_key(key), key);
    map.entry(target)
        .and_modify(|prev| *prev = (*prev).max(ts_ns))
        .or_insert(ts_ns);
}

/// Snapshot of self-telemetry drop, truncation, redaction, and receiver states
/// surfaced in `microscope agent status` and `GET /api/telemetry/status`.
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
    #[serde(default)]
    pub last_accepted_ns: Option<i64>,
    #[serde(default)]
    pub signal_freshness_ns: BTreeMap<String, i64>,
    #[serde(default)]
    pub receiver_freshness_ns: BTreeMap<String, i64>,
    #[serde(default)]
    pub queue_depth: Option<usize>,
    #[serde(default)]
    pub queue_capacity: Option<usize>,
    #[serde(default)]
    pub snapshot_ts_ns: Option<i64>,
}

impl TelemetryStatusSnapshot {
    #[must_use]
    pub fn total_drops(&self) -> u64 {
        self.drops
            .values()
            .copied()
            .fold(0_u64, u64::saturating_add)
    }

    #[must_use]
    pub fn total_refused(&self) -> u64 {
        self.refused
            .values()
            .copied()
            .fold(0_u64, u64::saturating_add)
    }

    #[must_use]
    pub fn total_truncations(&self) -> u64 {
        self.truncations
            .values()
            .copied()
            .fold(0_u64, u64::saturating_add)
    }

    #[must_use]
    pub fn queue_depth_availability(&self) -> MetricAvailability<u64> {
        MetricAvailability::from_option(self.queue_depth.map(|v| v as u64))
    }

    #[must_use]
    pub fn queue_capacity_availability(&self) -> MetricAvailability<u64> {
        MetricAvailability::from_option(self.queue_capacity.map(|v| v as u64))
    }

    /// Formats queue occupancy as `"{depth}/{capacity}"` or `"unavailable"` when unknown.
    #[must_use]
    pub fn queue_occupancy_label(&self) -> String {
        match (self.queue_depth, self.queue_capacity) {
            (Some(depth), Some(cap)) => format!("{depth}/{cap}"),
            _ => "unavailable".to_owned(),
        }
    }

    /// Formats freshness relative to `now_ns`, rendering missing freshness as `"unavailable"`.
    #[must_use]
    pub fn freshness_label(&self, now_ns: i64) -> String {
        format_freshness_ns(self.last_accepted_ns, now_ns)
    }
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
    last_accepted_ns: Option<i64>,
    signal_freshness_ns: BTreeMap<String, i64>,
    receiver_freshness_ns: BTreeMap<String, i64>,
    queue_depth: Option<usize>,
    queue_capacity: Option<usize>,
}

impl TelemetryStats {
    pub fn set_receiver_status(&self, name: &str, status: impl Into<String>) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        bounded_insert_string(&mut g.receivers, name, status.into());
    }

    pub fn record_drop(&self, source: &str, reason: &str, n: u64) {
        if n == 0 {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        bounded_add_pair(&mut g.drops, source, reason, n);
        drop(g);
    }

    /// Records events refused with retryable backpressure (e.g. HTTP 503 / gRPC `UNAVAILABLE`).
    pub fn record_refused(&self, source: &str, reason: &str, n: u64) {
        if n == 0 {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        bounded_add_pair(&mut g.refused, source, reason, n);
        drop(g);
    }

    pub fn record_truncation(&self, source: &str, reason: &str, n: u64) {
        if n == 0 {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        bounded_add_pair(&mut g.truncations, source, reason, n);
        drop(g);
    }

    pub fn record_redaction(&self, rule: &str, n: u64) {
        if n == 0 {
            return;
        }
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        bounded_add_single(&mut g.redactions, rule, n);
        drop(g);
    }

    /// Records freshness timestamp for an accepted event batch from `receiver` / `signal`.
    pub fn record_accepted(&self, receiver: &str, signal: Option<&str>, ts_ns: i64) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.last_accepted_ns = Some(g.last_accepted_ns.map_or(ts_ns, |prev| prev.max(ts_ns)));
        if !receiver.is_empty() {
            bounded_max_ts(&mut g.receiver_freshness_ns, receiver, ts_ns);
        }
        if let Some(sig) = signal
            && !sig.is_empty()
        {
            bounded_max_ts(&mut g.signal_freshness_ns, sig, ts_ns);
        }
    }

    /// Updates observed ingest queue occupancy `(depth, capacity)`.
    pub fn update_queue_occupancy(&self, depth: usize, capacity: usize) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.queue_depth = Some(depth);
        g.queue_capacity = Some(capacity);
    }

    #[must_use]
    pub fn last_accepted_ns(&self) -> Option<i64> {
        let g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.last_accepted_ns
    }

    #[must_use]
    pub fn queue_occupancy(&self) -> (Option<usize>, Option<usize>) {
        let g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        (g.queue_depth, g.queue_capacity)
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
            last_accepted_ns: g.last_accepted_ns,
            signal_freshness_ns: g.signal_freshness_ns.clone(),
            receiver_freshness_ns: g.receiver_freshness_ns.clone(),
            queue_depth: g.queue_depth,
            queue_capacity: g.queue_capacity,
            snapshot_ts_ns: Some(unix_now_ns()),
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
    ) -> crate::Result<Vec<Vec<u8>>> {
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
            if single.len() > max_post_bytes {
                return Err(crate::Error::PostTooLarge {
                    actual: single.len(),
                    max: max_post_bytes,
                });
            }
            out.push(single);
        }
        Ok(out)
    }
}

/// Sink receiving normalized batches on each chunk cut (`SpoolSink` in agent,
/// `LocalDuckDbSink` in `microscope run`, or an in-memory `Vec` in tests).
pub trait TelemetrySink: Send {
    fn emit(&mut self, batch: NormalizedBatch) -> crate::Result<()>;
}

/// Shared org/project sanitizer set updated dynamically by the fleet agent.
#[derive(Clone)]
pub struct SanitizerBundle {
    pub policy_version: u64,
    pub default: Arc<Sanitizer>,
    pub by_project: BTreeMap<String, Arc<Sanitizer>>,
}

impl std::fmt::Debug for SanitizerBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SanitizerBundle")
            .field("policy_version", &self.policy_version)
            .field("projects", &self.by_project.len())
            .finish_non_exhaustive()
    }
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
    /// Optional shared org + per-project sanitizers (used by the fleet agent so
    /// each chunk is sanitized once with the exact active policy).
    pub dynamic_sanitizers: Option<Arc<RwLock<SanitizerBundle>>>,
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
            dynamic_sanitizers: None,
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

struct ResolvedBatchCache {
    batch_id: u64,
    signal: u8,
    accepted: bool,
    sender: RawSenderContext,
    env: String,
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
    last_batch: Option<ResolvedBatchCache>,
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
            last_batch: None,
        }
    }

    pub fn set_sanitizer(&mut self, sanitizer: Sanitizer, policy_version: u32) {
        self.sanitizer = sanitizer;
        self.cfg.policy_version = policy_version;
        self.last_batch = None;
    }

    pub fn save_checkpoint(&self, clean_shutdown: bool) -> std::io::Result<()> {
        if let Some(path) = &self.cfg.checkpoint_path {
            self.counters
                .save_checkpoint(path, unix_now_ns(), clean_shutdown)?;
        }
        Ok(())
    }

    /// Processes a single `TelemetryEvent` into the current per-project buffer.
    pub fn ingest(&mut self, ev: TelemetryEvent) {
        self.ingest_inner(ev, false);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "handles log, span, metric, and histogram normalization with shared identity/sanitizer state"
    )]
    fn ingest_inner(&mut self, mut ev: TelemetryEvent, is_self_metric: bool) {
        let (batch_id, signal) = match &ev {
            TelemetryEvent::Log(r) => (r.sender.resource_batch_id, SignalSet::LOGS),
            TelemetryEvent::Span(r) => (r.sender.resource_batch_id, SignalSet::TRACES),
            TelemetryEvent::Metric(r) => (r.sender.resource_batch_id, SignalSet::METRICS),
            TelemetryEvent::Histogram(r) => (r.sender.resource_batch_id, SignalSet::METRICS),
        };

        let cached_hit = batch_id != 0
            && self
                .last_batch
                .as_ref()
                .is_some_and(|c| c.batch_id == batch_id && c.signal == signal);

        let (project, resolved_env, resolved_sender_from_cache) = if cached_hit {
            let Some(cached) = self.last_batch.as_ref() else {
                return;
            };
            if !cached.accepted {
                return;
            }
            (
                cached.sender.project.clone(),
                cached.env.clone(),
                Some(cached.sender.clone()),
            )
        } else {
            let sender = match &mut ev {
                TelemetryEvent::Log(r) => &mut r.sender,
                TelemetryEvent::Span(r) => &mut r.sender,
                TelemetryEvent::Metric(r) => &mut r.sender,
                TelemetryEvent::Histogram(r) => &mut r.sender,
            };
            self.enrich_identity(sender);
            let accepted = self.route(sender, signal);
            if !accepted {
                if batch_id != 0 {
                    self.last_batch = Some(ResolvedBatchCache {
                        batch_id,
                        signal,
                        accepted: false,
                        sender: RawSenderContext::default(),
                        env: String::new(),
                    });
                }
                return;
            }
            let res_trunc = cap_attrs_in_place(&mut sender.resource);
            if res_trunc > 0 && signal == SignalSet::LOGS {
                self.stats
                    .record_truncation("normalizer", "log_resource", res_trunc);
            }
            let env = self.resolve_env(&sender.env);
            if batch_id != 0 {
                self.last_batch = Some(ResolvedBatchCache {
                    batch_id,
                    signal,
                    accepted: true,
                    sender: sender.clone(),
                    env: env.clone(),
                });
            }
            (sender.project.take(), env, None)
        };

        if !is_self_metric {
            let signal_label = match &ev {
                TelemetryEvent::Log(_) => "logs",
                TelemetryEvent::Span(_) => "traces",
                TelemetryEvent::Metric(_) | TelemetryEvent::Histogram(_) => "metrics",
            };
            self.stats
                .record_accepted("normalizer", Some(signal_label), unix_now_ns());
        }

        match ev {
            TelemetryEvent::Log(mut raw) => {
                if let Some(s) = resolved_sender_from_cache {
                    raw.sender = s;
                }
                if truncate_utf8_in_place(&mut raw.body, MAX_LOG_BODY_BYTES) {
                    self.stats.record_truncation("normalizer", "log_body", 1);
                }
                let attr_trunc = cap_attrs_in_place(&mut raw.attrs);
                if attr_trunc > 0 {
                    self.stats
                        .record_truncation("normalizer", "log_attrs", attr_trunc);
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
                    body: raw.body,
                    service: raw.sender.service,
                    env: resolved_env,
                    version: raw.sender.version,
                    process: raw.sender.process,
                    container: raw.sender.container,
                    namespace: raw.sender.namespace,
                    scope: raw.scope,
                    resource: raw.sender.resource,
                    attrs: raw.attrs,
                };
                let buf = self.buffers.entry(project).or_default();
                buf.touch_ts(rec.ts_ns);
                buf.logs.push(rec);
            }
            TelemetryEvent::Span(mut raw) => {
                if let Some(s) = resolved_sender_from_cache {
                    raw.sender = s;
                }
                let attr_trunc = cap_attrs_in_place(&mut raw.attrs);
                if attr_trunc > 0 {
                    self.stats
                        .record_truncation("normalizer", "span_attrs", attr_trunc);
                }
                let events = raw
                    .events
                    .into_iter()
                    .map(|mut e| {
                        let _ = cap_attrs_in_place(&mut e.attrs);
                        SpanEventRecord {
                            ts_ns: e.ts_ns,
                            name: e.name,
                            attrs: e.attrs,
                        }
                    })
                    .collect();
                let links = raw
                    .links
                    .into_iter()
                    .map(|mut l| {
                        let _ = cap_attrs_in_place(&mut l.attrs);
                        SpanLinkRecord {
                            trace_id: l.trace_id,
                            span_id: l.span_id,
                            attrs: l.attrs,
                        }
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
                    env: resolved_env,
                    version: raw.sender.version,
                    process: raw.sender.process,
                    container: raw.sender.container,
                    namespace: raw.sender.namespace,
                    scope: raw.scope,
                    resource: raw.sender.resource,
                    attrs: raw.attrs,
                    events,
                    links,
                };
                let buf = self.buffers.entry(project).or_default();
                buf.touch_ts(rec.ts_ns);
                buf.spans.push(rec);
            }
            TelemetryEvent::Metric(mut raw) => {
                if let Some(s) = resolved_sender_from_cache {
                    raw.sender = s;
                }
                let attr_trunc = cap_attrs_in_place(&mut raw.labels);
                if attr_trunc > 0 {
                    self.stats
                        .record_truncation("normalizer", "metric_labels", attr_trunc);
                }
                let mut series_rec = MetricSeriesRecord {
                    series: 0,
                    metric: raw.name.clone(),
                    service: raw.sender.service,
                    env: resolved_env,
                    version: raw.sender.version,
                    process: raw.sender.process,
                    container: raw.sender.container,
                    namespace: raw.sender.namespace,
                    kind: raw.kind.as_str().to_owned(),
                    unit: raw.unit,
                    temporality: if raw.is_delta { 1 } else { 2 },
                    monotonic: raw.monotonic,
                    bounds: Vec::new(),
                    resource: raw.sender.resource,
                    attrs: raw.labels,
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
            TelemetryEvent::Histogram(mut raw) => {
                if let Some(s) = resolved_sender_from_cache {
                    raw.sender = s;
                }
                let attr_trunc = cap_attrs_in_place(&mut raw.labels);
                if attr_trunc > 0 {
                    self.stats
                        .record_truncation("normalizer", "histogram_labels", attr_trunc);
                }
                let mut series_rec = MetricSeriesRecord {
                    series: 0,
                    metric: raw.name.clone(),
                    service: raw.sender.service,
                    env: resolved_env,
                    version: raw.sender.version,
                    process: raw.sender.process,
                    container: raw.sender.container,
                    namespace: raw.sender.namespace,
                    kind: "histogram".to_owned(),
                    unit: raw.unit,
                    temporality: if raw.is_delta { 1 } else { 2 },
                    monotonic: true,
                    bounds: raw.bounds.clone(),
                    resource: raw.sender.resource,
                    attrs: raw.labels,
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
        self.last_batch = None;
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
            let dyn_san = self.cfg.dynamic_sanitizers.as_ref().map(|lock| {
                let g = lock.read().unwrap_or_else(PoisonError::into_inner);
                let san = project
                    .as_deref()
                    .and_then(|p| g.by_project.get(&p.to_ascii_lowercase()))
                    .unwrap_or(&g.default);
                (g.policy_version, Arc::clone(san))
            });
            let (policy_version, sanitizer): (u64, &Sanitizer) = match &dyn_san {
                Some((ver, san)) => (*ver, san.as_ref()),
                None => (u64::from(self.cfg.policy_version), &self.sanitizer),
            };
            let meta = TelemetryMeta {
                agent: self.cfg.agent_id,
                number: seq,
                start_ns,
                end_ns,
                policy: policy_version,
                rules: "default".to_owned(),
                sanitizer_counts: Vec::new(),
            };

            let logs = (!buf.logs.is_empty()).then(|| {
                let mut chunk = LogsChunk {
                    meta: meta.clone(),
                    records: buf.logs,
                };
                sanitize_logs_chunk(&mut chunk, sanitizer);
                self.record_sanitizer_rows(&chunk.meta.sanitizer_counts);
                chunk
            });
            let traces = (!buf.spans.is_empty()).then(|| {
                let mut chunk = TracesChunk {
                    meta: meta.clone(),
                    spans: buf.spans,
                };
                sanitize_traces_chunk(&mut chunk, sanitizer);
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
                sanitize_metrics_chunk(&mut chunk, sanitizer);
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

    #[expect(
        clippy::cast_precision_loss,
        reason = "internal drop and refusal counter totals feed f64 self-metrics"
    )]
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
            self.ingest_inner(TelemetryEvent::Metric(m), true);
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

fn truncate_utf8_in_place(s: &mut String, max_bytes: usize) -> bool {
    if s.len() <= max_bytes {
        return false;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    true
}

fn cap_attrs_in_place(attrs: &mut BTreeMap<String, String>) -> u64 {
    let mut truncated = 0_u64;
    while attrs.len() > MAX_ATTRS_PER_RECORD {
        attrs.pop_last();
        truncated = truncated.saturating_add(1);
    }
    for val in attrs.values_mut() {
        if truncate_utf8_in_place(val, MAX_ATTR_VALUE_BYTES) {
            truncated = truncated.saturating_add(1);
        }
    }
    truncated
}

#[cfg(test)]
#[path = "normalizer_tests.rs"]
mod tests;
