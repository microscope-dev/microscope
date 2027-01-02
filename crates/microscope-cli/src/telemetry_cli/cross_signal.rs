//! Cross-signal correlation, live-tail buffers, and canonical [`Selection`] builders.
//!
//! Enforces exact `i128` half-open `[from_ns, to_ns)` filtering shared between
//! interactive telemetry views and `--selection-json`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use anyhow::{Context as _, Result};
use microscope_data::capture::Capture;
use microscope_engine::profiler::{Granularity, Keys, Look, NO_KEY, Query};
use microscope_visual::project::{
    ColumnSpec, HistogramBucket, RowsData, explicit_histogram_buckets,
    exponential_histogram_buckets, format_bucket_label, parse_timestamp_i128,
};
use microscope_visual::selection::{
    DrillDownAction, Selection, SelectionValue, TimeIntervalNs, is_valid_trace_id,
    sanitize_display_text,
};
use microscope_visual::{ProfileFrame, ProfileTree};

use super::{ExecutedQuery, QueryTarget, execute_query, row_to_object, sql_quote};
use crate::local_store::LocalStore;

/// Default maximum rows kept in an interactive live-tail ring buffer.
pub const DEFAULT_LIVE_TAIL_CAPACITY: usize = 2_048;

/// Reconciled accounting summary produced when resuming a paused [`LiveTailBuffer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResumeSummary {
    /// Total events ingested while the display was paused.
    pub arrived: u64,
    /// Events retained in the bounded pending buffer and applied on resume.
    pub applied: u64,
    /// Events evicted from the bounded pending buffer while paused (`arrived == applied + dropped`).
    pub dropped: u64,
}

/// Bounded ring buffer supporting live-tail ingestion with display pause/resume
/// and exact, lossless skipped-event accounting (`applied + dropped == arrived`).
#[derive(Clone, Debug)]
pub struct LiveTailBuffer<T> {
    capacity: usize,
    paused: bool,
    visible: VecDeque<T>,
    pending: VecDeque<T>,
    total_ingested: u64,
    evicted_live: u64,
    arrived_while_paused: u64,
    dropped_while_paused: u64,
    last_resume: Option<ResumeSummary>,
}

impl<T> LiveTailBuffer<T> {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            paused: false,
            visible: VecDeque::with_capacity(cap.min(256)),
            pending: VecDeque::new(),
            total_ingested: 0,
            evicted_live: 0,
            arrived_while_paused: 0,
            dropped_while_paused: 0,
            last_resume: None,
        }
    }

    #[must_use]
    pub fn from_initial(capacity: usize, items: Vec<T>) -> Self {
        let mut buf = Self::new(capacity);
        for item in items {
            buf.push(item);
        }
        buf
    }

    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    #[must_use]
    pub const fn is_paused(&self) -> bool {
        self.paused
    }

    #[must_use]
    pub fn visible_len(&self) -> usize {
        self.visible.len()
    }

    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    #[must_use]
    pub const fn total_ingested(&self) -> u64 {
        self.total_ingested
    }

    #[must_use]
    pub const fn evicted_live(&self) -> u64 {
        self.evicted_live
    }

    #[must_use]
    pub const fn arrived_while_paused(&self) -> u64 {
        self.arrived_while_paused
    }

    #[must_use]
    pub const fn dropped_while_paused(&self) -> u64 {
        self.dropped_while_paused
    }

    #[must_use]
    pub const fn last_resume(&self) -> Option<ResumeSummary> {
        self.last_resume
    }

    pub fn visible_iter(&self) -> impl Iterator<Item = &T> {
        self.visible.iter()
    }

    #[must_use]
    pub fn visible_get(&self, idx: usize) -> Option<&T> {
        self.visible.get(idx)
    }

    /// Pushes one newly ingested event while respecting the bounded ring cap.
    /// When paused, visible rows stay frozen and ingestion continues into `pending`.
    pub fn push(&mut self, item: T) {
        self.total_ingested = self.total_ingested.saturating_add(1);
        if self.paused {
            self.arrived_while_paused = self.arrived_while_paused.saturating_add(1);
            if self.pending.len() >= self.capacity {
                let _ = self.pending.pop_front();
                self.dropped_while_paused = self.dropped_while_paused.saturating_add(1);
            }
            self.pending.push_back(item);
        } else {
            if self.visible.len() >= self.capacity {
                let _ = self.visible.pop_front();
                self.evicted_live = self.evicted_live.saturating_add(1);
            }
            self.visible.push_back(item);
        }
    }

    /// Freezes the visible slice while continuing bounded background ingestion.
    pub fn pause(&mut self) {
        if !self.paused {
            self.paused = true;
            self.arrived_while_paused = 0;
            self.dropped_while_paused = 0;
            self.pending.clear();
        }
    }

    /// Unfreezes the visible slice, reconciling queued events into `visible`
    /// and returning exact `(arrived, applied, dropped)` counts.
    pub fn resume(&mut self) -> Option<ResumeSummary> {
        if !self.paused {
            return None;
        }
        self.paused = false;
        let arrived = self.arrived_while_paused;
        let dropped = self.dropped_while_paused;
        let applied = self.pending.len() as u64;
        while let Some(item) = self.pending.pop_front() {
            if self.visible.len() >= self.capacity {
                let _ = self.visible.pop_front();
                self.evicted_live = self.evicted_live.saturating_add(1);
            }
            self.visible.push_back(item);
        }
        self.arrived_while_paused = 0;
        self.dropped_while_paused = 0;
        let summary = ResumeSummary {
            arrived,
            applied,
            dropped,
        };
        self.last_resume = Some(summary);
        Some(summary)
    }

    /// Toggles pause/resume state. Returns `Some(ResumeSummary)` when resuming.
    pub fn toggle_pause(&mut self) -> Option<ResumeSummary> {
        if self.paused {
            self.resume()
        } else {
            self.pause();
            None
        }
    }

    /// Compact live/paused badge for the interactive status strip.
    #[must_use]
    pub fn status_badge(&self) -> String {
        if self.paused {
            format!(
                "PAUSED (+{} new, {} skipped)",
                self.arrived_while_paused, self.dropped_while_paused
            )
        } else if let Some(s) = self.last_resume
            && s.arrived > 0
        {
            format!("LIVE (resumed +{}, {} skipped)", s.applied, s.dropped)
        } else {
            "LIVE".to_owned()
        }
    }
}

/// One explicit or exponential latency/value histogram bucket with its exact
/// `[from_ns, to_ns)` time window.
#[derive(Clone, Debug, PartialEq)]
pub struct HistogramBucketItem {
    pub metric_name: String,
    pub service: Option<String>,
    pub unit: String,
    pub lower: f64,
    pub upper: f64,
    pub count: u64,
    pub label: String,
    pub interval_ns: TimeIntervalNs,
}

/// One trace span row for waterfall rendering and cross-signal drill-down.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpanItem {
    pub ts_ns: i128,
    pub duration_ns: u64,
    pub service: String,
    pub name: String,
    pub status: String,
    pub trace_id: String,
    pub span_id: String,
    pub parent_id: String,
    pub pid: u32,
    pub tid: u32,
}

impl SpanItem {
    #[must_use]
    pub fn has_valid_trace_id(&self) -> bool {
        is_valid_trace_id(&self.trace_id)
    }

    /// Exact half-open `[ts_ns, ts_ns + duration_ns)` interval for this span.
    #[must_use]
    pub fn interval_ns(&self) -> Option<TimeIntervalNs> {
        let dur = i128::from(self.duration_ns.max(1));
        TimeIntervalNs::new(self.ts_ns, self.ts_ns.saturating_add(dur))
    }
}

/// One sanitized log row for log-stream rendering and trace correlation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogItem {
    pub ts_ns: i128,
    pub severity: String,
    pub service: String,
    pub body: String,
    pub trace_id: String,
    pub span_id: String,
}

impl LogItem {
    #[must_use]
    pub fn has_valid_trace_id(&self) -> bool {
        is_valid_trace_id(&self.trace_id)
    }
}

/// Correlated CPU profile slice built over exact half-open `[from_ns, to_ns)`
/// and filtered to a specific service/process.
#[derive(Clone, Debug)]
pub struct CorrelatedProfile {
    pub tree: ProfileTree,
    pub sample_count: u64,
    pub service: Option<String>,
    pub interval_ns: TimeIntervalNs,
}

/// Intersects two half-open intervals, returning `None` if disjoint.
#[must_use]
pub fn intersect_intervals(a: TimeIntervalNs, b: TimeIntervalNs) -> Option<TimeIntervalNs> {
    TimeIntervalNs::new(a.from_ns.max(b.from_ns), a.to_ns.min(b.to_ns))
}

/// Checks whether a span's `duration_ns` falls in the half-open histogram bucket `(lower, upper]`.
#[must_use]
pub fn duration_in_bucket_ns(duration_ns: u64, lower: f64, upper: f64, unit: &str) -> bool {
    let scale = match unit.to_ascii_lowercase().as_str() {
        "ns" | "nanoseconds" => 1.0,
        "us" | "microseconds" => 1_000.0,
        "s" | "sec" | "seconds" => 1_000_000_000.0,
        _ => 1_000_000.0, // default ms
    };
    #[expect(
        clippy::cast_precision_loss,
        reason = "span duration comparison against f64 histogram bucket boundaries"
    )]
    let dur = duration_ns as f64;
    let lo_ns = if lower.is_finite() {
        lower * scale
    } else {
        f64::NEG_INFINITY
    };
    let hi_ns = if upper.is_finite() {
        upper * scale
    } else {
        f64::INFINITY
    };
    let above_low = if lo_ns <= 0.0 {
        dur >= 0.0
    } else {
        dur > lo_ns
    };
    above_low && dur <= hi_ns
}

/// Returns `true` if a `Capture` process name matches `service` (exact match or
/// executable basename match; never matches a different service).
#[must_use]
pub fn process_matches_service(process_name: &str, service: &str) -> bool {
    let proc_clean = process_name.trim();
    let svc_clean = service.trim();
    if svc_clean.is_empty() {
        return true;
    }
    if proc_clean.is_empty() {
        return false;
    }
    if proc_clean == svc_clean {
        return true;
    }
    proc_clean
        .rsplit('/')
        .next()
        .is_some_and(|base| base == svc_clean)
}

/// Correlates `cap` to `[interval.from_ns, interval.to_ns)` using `Look::Code`
/// (hiding interpreter/runtime frames by default).
#[must_use]
pub fn correlate_profile_for_interval(
    cap: &Capture,
    service: Option<&str>,
    pid: Option<u32>,
    tid: Option<u32>,
    interval: TimeIntervalNs,
) -> CorrelatedProfile {
    correlate_profile_for_interval_with_look(cap, service, pid, tid, interval, Look::Code)
}

fn matching_capture_threads(
    cap: &Capture,
    svc_filter: Option<&str>,
    pid_filter: Option<u32>,
    tid_filter: Option<u32>,
) -> Option<Vec<u32>> {
    if svc_filter.is_none() && pid_filter.is_none() && tid_filter.is_none() {
        return None;
    }
    let mut matched = Vec::new();
    for (idx, thread) in cap.threads.iter().enumerate() {
        let Some(process) = cap.processes.get(thread.process as usize) else {
            continue;
        };
        if let Some(svc) = svc_filter
            && !process_matches_service(cap.string(process.name), svc)
        {
            continue;
        }
        if let Some(want_pid) = pid_filter
            && process.pid != want_pid
        {
            continue;
        }
        if let Some(want_tid) = tid_filter
            && thread.tid != want_tid
        {
            continue;
        }
        if let Ok(idx_u32) = u32::try_from(idx) {
            matched.push(idx_u32);
        }
    }
    Some(matched)
}

/// Filters `cap` to samples strictly inside half-open `[interval.from_ns, interval.to_ns)`
/// and matching `service` (plus optional `pid`/`tid`) using explicit stack visibility `look`.
#[must_use]
pub fn correlate_profile_for_interval_with_look(
    cap: &Capture,
    service: Option<&str>,
    pid: Option<u32>,
    tid: Option<u32>,
    interval: TimeIntervalNs,
    look: Look,
) -> CorrelatedProfile {
    let svc_filter = service.map(str::trim).filter(|s| !s.is_empty());
    let pid_filter = pid.filter(|&p| p > 0);
    let tid_filter = tid.filter(|&t| t > 0);

    let threads = matching_capture_threads(cap, svc_filter, pid_filter, tid_filter);
    if threads.as_ref().is_some_and(Vec::is_empty) {
        return CorrelatedProfile {
            tree: ProfileTree {
                frames: Vec::new(),
                unit: "nanoseconds".to_owned(),
                from_ns: Some(interval.from_ns.to_string()),
                to_ns: Some(interval.to_ns.to_string()),
                resolution: None,
                truncated: false,
                functions: None,
            },
            sample_count: 0,
            service: svc_filter.map(str::to_owned),
            interval_ns: interval,
        };
    }

    let from_i64 = i64::try_from(interval.from_ns).unwrap_or(i64::MIN);
    let to_i64 = i64::try_from(interval.to_ns).unwrap_or(i64::MAX);
    let keys = Keys::new(cap, Granularity::Function);
    let query = Query {
        range: Some((from_i64, to_i64)),
        threads,
        look,
        ..Query::default()
    };
    let call_tree = keys.aggregate(&query);

    let mut frames = Vec::with_capacity(call_tree.len());
    let mut index_map: Vec<Option<usize>> = vec![None; call_tree.len()];
    for i in 0..call_tree.len() {
        let own = call_tree.own.get(i).copied().unwrap_or(0);
        let total = call_tree.total.get(i).copied().unwrap_or(0);
        if total == 0 && own == 0 {
            continue;
        }
        let key_raw = call_tree.key.get(i).copied().unwrap_or(0);
        let parent_raw = call_tree.parent.get(i).copied().unwrap_or(NO_KEY);
        let parent = if parent_raw == NO_KEY {
            None
        } else {
            index_map.get(parent_raw as usize).copied().flatten()
        };
        let depth = call_tree.depth.get(i).copied().unwrap_or(0) as usize;
        let new_idx = frames.len();
        if let Some(slot) = index_map.get_mut(i) {
            *slot = Some(new_idx);
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "profile weights fit f64 display"
        )]
        frames.push(ProfileFrame {
            key: format!("f{new_idx}"),
            name: sanitize_display_text(&keys.exact_name(key_raw)),
            parent,
            depth,
            self_weight: own as f64,
            inclusive: total as f64,
            baseline: None,
        });
    }

    CorrelatedProfile {
        tree: ProfileTree {
            frames,
            unit: "nanoseconds".to_owned(),
            from_ns: Some(interval.from_ns.to_string()),
            to_ns: Some(interval.to_ns.to_string()),
            resolution: None,
            truncated: false,
            functions: None,
        },
        sample_count: call_tree.samples,
        service: svc_filter.map(str::to_owned),
        interval_ns: interval,
    }
}

/// Loads and correlates `<run_dir>/profile.usprof` when targeting a local run
/// using `Look::Code` (hiding interpreter/runtime frames by default).
#[must_use]
pub fn load_correlated_profile(
    target: &QueryTarget,
    service: Option<&str>,
    pid: Option<u32>,
    tid: Option<u32>,
    interval: TimeIntervalNs,
) -> Option<CorrelatedProfile> {
    load_correlated_profile_with_look(target, service, pid, tid, interval, Look::Code)
}

/// Loads and correlates `<run_dir>/profile.usprof` when targeting a local run
/// with explicit stack visibility `look`.
#[must_use]
pub fn load_correlated_profile_with_look(
    target: &QueryTarget,
    service: Option<&str>,
    pid: Option<u32>,
    tid: Option<u32>,
    interval: TimeIntervalNs,
    look: Look,
) -> Option<CorrelatedProfile> {
    let run_dir = target.local_run_dir()?;
    let bytes = std::fs::read(run_dir.join("profile.usprof")).ok()?;
    let read = microscope_data::capture::file::read(&bytes).ok()?;
    Some(correlate_profile_for_interval_with_look(
        &read.capture,
        service,
        pid,
        tid,
        interval,
        look,
    ))
}

/// Returns `true` if the target local run has a readable `profile.usprof`.
#[must_use]
pub fn target_has_profile(target: &QueryTarget) -> bool {
    target
        .local_run_dir()
        .is_some_and(|dir| dir.join("profile.usprof").is_file())
}

/// Loads explicit or exponential histogram buckets for `metric_name` from a
/// local `DuckDB` or live `LocalUds` run, strictly filtering rows to half-open
/// `[interval.from_ns, interval.to_ns)`.
pub fn load_histogram_buckets(
    target: &QueryTarget,
    metric_name: &str,
    service: Option<&str>,
    interval: TimeIntervalNs,
) -> Result<Vec<HistogramBucketItem>> {
    match target {
        QueryTarget::LocalDuckDb { db_path, .. } => {
            let store = LocalStore::open_read_only(db_path)?;
            query_histogram_buckets_from_store(&store, metric_name, service, interval)
        }
        QueryTarget::LocalUds { sock_path, .. } => {
            let req = super::uds_server::HistogramBucketsRequest {
                metric_name: metric_name.to_owned(),
                service: service.map(str::to_owned),
                from_ns: i64::try_from(interval.from_ns).unwrap_or(0),
                to_ns: i64::try_from(interval.to_ns).unwrap_or(i64::MAX),
            };
            let wire: Vec<super::uds_server::WireHistogramBucket> =
                super::uds_post_json(sock_path, "/api/query/histograms", &req)?;
            Ok(wire
                .into_iter()
                .map(|b| HistogramBucketItem {
                    metric_name: b.metric_name,
                    service: b.service,
                    unit: b.unit,
                    lower: b.lower.unwrap_or(f64::NEG_INFINITY),
                    upper: b.upper.unwrap_or(f64::INFINITY),
                    count: b.count,
                    label: b.label,
                    interval_ns: TimeIntervalNs::new(i128::from(b.from_ns), i128::from(b.to_ns))
                        .unwrap_or(interval),
                })
                .collect())
        }
        QueryTarget::Remote { .. } => Ok(Vec::new()),
    }
}

/// Queries explicit or exponential histogram buckets directly from an open [`LocalStore`],
/// strictly filtering rows to half-open `[interval.from_ns, interval.to_ns)`.
pub fn query_histogram_buckets_from_store(
    store: &LocalStore,
    metric_name: &str,
    service: Option<&str>,
    interval: TimeIntervalNs,
) -> Result<Vec<HistogramBucketItem>> {
    let from_i64 = i64::try_from(interval.from_ns).unwrap_or(0);
    let to_i64 = i64::try_from(interval.to_ns).unwrap_or(i64::MAX);

    let sql = if service.is_some() {
        "SELECT ts_ns, unit, scale, CAST(bounds AS VARCHAR), CAST(counts_increase AS VARCHAR), \
         zero_count_increase, positive_offset, negative_offset, \
         CAST(negative_counts_increase AS VARCHAR) \
         FROM metric_histograms \
         WHERE name = ? AND service = ? AND ts_ns >= ? AND ts_ns < ? \
         ORDER BY ts_ns ASC"
    } else {
        "SELECT ts_ns, unit, scale, CAST(bounds AS VARCHAR), CAST(counts_increase AS VARCHAR), \
         zero_count_increase, positive_offset, negative_offset, \
         CAST(negative_counts_increase AS VARCHAR) \
         FROM metric_histograms \
         WHERE name = ? AND ts_ns >= ? AND ts_ns < ? \
         ORDER BY ts_ns ASC"
    };

    let mut stmt = store
        .connection()
        .prepare(sql)
        .context("failed to prepare histogram bucket query")?;

    let mut rows = if let Some(svc) = service {
        stmt.query(duckdb::params![metric_name, svc, from_i64, to_i64])?
    } else {
        stmt.query(duckdb::params![metric_name, from_i64, to_i64])?
    };

    let mut agg: BTreeMap<(u64, u64), (f64, f64, u64)> = BTreeMap::new();
    let mut unit_seen = String::new();
    while let Some(row) = rows.next()? {
        let ts_ns: i64 = row.get(0)?;
        if !interval.contains(i128::from(ts_ns)) {
            continue;
        }
        let unit: String = row.get(1)?;
        if unit_seen.is_empty() && !unit.is_empty() {
            unit_seen = unit;
        }
        let scale: i8 = row.get(2)?;
        let bounds_str: String = row.get(3)?;
        let counts_str: String = row.get(4)?;
        let zero_count: u64 = row.get(5)?;
        let pos_off: i32 = row.get(6)?;
        let neg_off: i32 = row.get(7)?;
        let neg_counts_str: String = row.get(8)?;

        let row_buckets: Vec<HistogramBucket> = if scale == i8::MIN {
            let bounds = parse_duck_f64_list(&bounds_str);
            let counts = parse_duck_u64_list(&counts_str);
            explicit_histogram_buckets(&bounds, &counts, &unit_seen)
        } else {
            let pos = parse_duck_u64_list(&counts_str);
            let neg = parse_duck_u64_list(&neg_counts_str);
            exponential_histogram_buckets(
                scale, zero_count, pos_off, &pos, neg_off, &neg, &unit_seen,
            )
        };
        for b in row_buckets {
            let key = (b.lower.to_bits(), b.upper.to_bits());
            let entry = agg.entry(key).or_insert((b.lower, b.upper, 0));
            entry.2 = entry.2.saturating_add(b.count);
        }
    }

    let mut items: Vec<HistogramBucketItem> = agg
        .into_values()
        .map(|(lower, upper, count)| HistogramBucketItem {
            metric_name: metric_name.to_owned(),
            service: service.map(str::to_owned),
            unit: unit_seen.clone(),
            lower,
            upper,
            count,
            label: format_bucket_label(lower, upper, &unit_seen),
            interval_ns: interval,
        })
        .collect();
    items.sort_by(|a, b| {
        a.lower
            .total_cmp(&b.lower)
            .then_with(|| a.upper.total_cmp(&b.upper))
    });
    Ok(items)
}

fn parse_duck_f64_list(raw: &str) -> Vec<f64> {
    raw.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .filter_map(|part| part.trim().parse::<f64>().ok())
        .collect()
}

fn parse_duck_u64_list(raw: &str) -> Vec<u64> {
    raw.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .filter_map(|part| part.trim().parse::<u64>().ok())
        .collect()
}

/// Loads spans strictly inside half-open `[interval.from_ns, interval.to_ns)`.
/// When `bucket_range` is `Some((lower, upper, unit))`, prefers spans matching
/// the bucket's duration range `(lower, upper]`.
pub fn load_spans_for_bucket(
    target: &QueryTarget,
    service: Option<&str>,
    interval: TimeIntervalNs,
    bucket_range: Option<(f64, f64, &str)>,
) -> Result<Vec<SpanItem>> {
    let from_i64 = i64::try_from(interval.from_ns).unwrap_or(0);
    let to_i64 = i64::try_from(interval.to_ns).unwrap_or(i64::MAX);
    let where_svc = service.map_or_else(String::new, |svc| {
        format!(" WHERE service = {}", sql_quote(svc))
    });
    let sql = format!(
        "SELECT ts, duration, service, name, status, trace_id, span_id, parent_id, pid, tid \
         FROM spans{where_svc} ORDER BY ts ASC LIMIT 500"
    );
    let res = execute_query(target, &sql, from_i64, to_i64)?;
    let all = spans_from_query(&res, Some(interval));
    if let Some((lo, hi, unit)) = bucket_range {
        let matched: Vec<SpanItem> = all
            .into_iter()
            .filter(|sp| duration_in_bucket_ns(sp.duration_ns, lo, hi, unit))
            .collect();
        return Ok(matched);
    }
    Ok(all)
}

/// Loads logs strictly linked to a valid 32-hex `trace_id`. Returns empty when
/// `trace_id` is absent or invalid (direct log link disabled).
pub fn load_logs_for_trace(
    target: &QueryTarget,
    trace_id: &str,
    interval: Option<TimeIntervalNs>,
) -> Result<Vec<LogItem>> {
    if !is_valid_trace_id(trace_id) {
        return Ok(Vec::new());
    }
    let (from_i64, to_i64) = interval.map_or((0, i64::MAX), |iv| {
        (
            i64::try_from(iv.from_ns).unwrap_or(0),
            i64::try_from(iv.to_ns).unwrap_or(i64::MAX),
        )
    });
    let sql = format!(
        "SELECT ts, severity, service, body, trace_id, span_id \
         FROM logs WHERE trace_id = {} ORDER BY ts ASC LIMIT 500",
        sql_quote(trace_id)
    );
    let res = execute_query(target, &sql, from_i64, to_i64)?;
    Ok(logs_from_query(&res, interval))
}

/// Converts a SQL `spans` query result into [`SpanItem`]s, enforcing exact
/// half-open `[from_ns, to_ns)` filtering when `interval` is given.
#[must_use]
pub fn spans_from_query(res: &ExecutedQuery, interval: Option<TimeIntervalNs>) -> Vec<SpanItem> {
    let mut out = Vec::with_capacity(res.rows.len());
    for row in &res.rows {
        let obj = row_to_object(&res.columns, row);
        let ts_ns = obj.get("ts").and_then(parse_timestamp_i128).unwrap_or(0);
        if let Some(iv) = interval
            && !iv.contains(ts_ns)
        {
            continue;
        }
        let get_str = |k: &str| {
            obj.get(k)
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let duration_ns = obj
            .get("duration")
            .or_else(|| obj.get("duration_ns"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let pid = obj
            .get("pid")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let tid = obj
            .get("tid")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        out.push(SpanItem {
            ts_ns,
            duration_ns,
            service: sanitize_display_text(&get_str("service")),
            name: sanitize_display_text(&get_str("name")),
            status: sanitize_display_text(&get_str("status")),
            trace_id: get_str("trace_id"),
            span_id: get_str("span_id"),
            parent_id: get_str("parent_id"),
            pid,
            tid,
        });
    }
    out
}

/// Converts a SQL `logs` query result into sanitized [`LogItem`]s, enforcing exact
/// half-open `[from_ns, to_ns)` filtering when `interval` is given.
#[must_use]
pub fn logs_from_query(res: &ExecutedQuery, interval: Option<TimeIntervalNs>) -> Vec<LogItem> {
    let mut out = Vec::with_capacity(res.rows.len());
    for row in &res.rows {
        let obj = row_to_object(&res.columns, row);
        let ts_ns = obj.get("ts").and_then(parse_timestamp_i128).unwrap_or(0);
        if let Some(iv) = interval
            && !iv.contains(ts_ns)
        {
            continue;
        }
        let get_str = |k: &str| {
            obj.get(k)
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        out.push(LogItem {
            ts_ns,
            severity: sanitize_display_text(&get_str("severity")),
            service: sanitize_display_text(&get_str("service")),
            body: sanitize_display_text(&get_str("body")),
            trace_id: get_str("trace_id"),
            span_id: get_str("span_id"),
        });
    }
    out
}

/// Breaks any cyclic `parent_id` edges so untrusted span traces render cleanly
/// through `Projection::Waterfall` without triggering a cycle error.
#[must_use]
pub fn break_span_cycles_for_display(spans: &[SpanItem]) -> Vec<SpanItem> {
    let mut cleaned = spans.to_vec();
    let mut index_by_key: BTreeMap<(String, String), usize> = BTreeMap::new();
    for (idx, sp) in cleaned.iter_mut().enumerate() {
        if sp.span_id.is_empty() {
            sp.span_id = format!("row-{idx}");
        }
        let base = sp.span_id.clone();
        let mut suffix = 1_usize;
        while index_by_key.contains_key(&(sp.trace_id.clone(), sp.span_id.clone())) {
            sp.span_id = format!("{base}-{suffix}");
            suffix = suffix.saturating_add(1);
        }
        index_by_key.insert((sp.trace_id.clone(), sp.span_id.clone()), idx);
    }

    // Detect cycles by walking parent pointers from each node; sever back-edge to orphan.
    let mut break_indices = Vec::new();
    for start in 0..cleaned.len() {
        let mut seen = BTreeSet::new();
        let mut cur = start;
        while seen.insert(cur) {
            let Some(sp) = cleaned.get(cur) else {
                break;
            };
            if sp.parent_id.is_empty() {
                break;
            }
            let Some(&parent_idx) = index_by_key.get(&(sp.trace_id.clone(), sp.parent_id.clone()))
            else {
                break;
            };
            if seen.contains(&parent_idx) {
                break_indices.push(cur);
                break;
            }
            cur = parent_idx;
        }
    }
    for idx in break_indices {
        if let Some(sp) = cleaned.get_mut(idx) {
            sp.parent_id.clear();
        }
    }
    cleaned
}

/// Converts [`SpanItem`]s into [`RowsData`] ready for `Projection::Waterfall`.
#[must_use]
pub fn spans_to_waterfall_rows(spans: &[SpanItem], interval: Option<TimeIntervalNs>) -> RowsData {
    let safe = break_span_cycles_for_display(spans);
    let rows = safe
        .iter()
        .map(|sp| {
            vec![
                serde_json::Value::String(sp.ts_ns.to_string()),
                serde_json::json!(sp.duration_ns),
                serde_json::json!(sp.name),
                serde_json::json!(sp.span_id),
                if sp.parent_id.is_empty() {
                    serde_json::Value::Null
                } else {
                    serde_json::json!(sp.parent_id)
                },
                serde_json::json!(sp.trace_id),
                serde_json::json!(sp.service),
                serde_json::json!(sp.status),
            ]
        })
        .collect();
    RowsData {
        columns: vec![
            ColumnSpec {
                name: "ts".to_owned(),
                col_type: "timestamp".to_owned(),
                unit: Some("ns".to_owned()),
            },
            ColumnSpec {
                name: "duration_ns".to_owned(),
                col_type: "duration".to_owned(),
                unit: Some("ns".to_owned()),
            },
            ColumnSpec {
                name: "name".to_owned(),
                col_type: "string".to_owned(),
                unit: None,
            },
            ColumnSpec {
                name: "span_id".to_owned(),
                col_type: "string".to_owned(),
                unit: None,
            },
            ColumnSpec {
                name: "parent_id".to_owned(),
                col_type: "string".to_owned(),
                unit: None,
            },
            ColumnSpec {
                name: "trace_id".to_owned(),
                col_type: "string".to_owned(),
                unit: None,
            },
            ColumnSpec {
                name: "service".to_owned(),
                col_type: "string".to_owned(),
                unit: None,
            },
            ColumnSpec {
                name: "status".to_owned(),
                col_type: "string".to_owned(),
                unit: None,
            },
        ],
        rows,
        from_ns: interval.map(|iv| iv.from_ns.to_string()),
        to_ns: interval.map(|iv| iv.to_ns.to_string()),
        resolution: None,
        truncated: false,
    }
}

/// Converts [`LogItem`]s into [`RowsData`] ready for `Projection::Logs`.
#[must_use]
pub fn logs_to_rows(logs: &[LogItem], interval: Option<TimeIntervalNs>) -> RowsData {
    let rows = logs
        .iter()
        .map(|l| {
            vec![
                serde_json::Value::String(l.ts_ns.to_string()),
                serde_json::json!(l.severity),
                serde_json::json!(l.body),
                serde_json::json!(l.service),
                serde_json::json!(l.trace_id),
            ]
        })
        .collect();
    RowsData {
        columns: vec![
            ColumnSpec {
                name: "ts".to_owned(),
                col_type: "timestamp".to_owned(),
                unit: Some("ns".to_owned()),
            },
            ColumnSpec {
                name: "severity".to_owned(),
                col_type: "string".to_owned(),
                unit: None,
            },
            ColumnSpec {
                name: "body".to_owned(),
                col_type: "string".to_owned(),
                unit: None,
            },
            ColumnSpec {
                name: "service".to_owned(),
                col_type: "string".to_owned(),
                unit: None,
            },
            ColumnSpec {
                name: "trace_id".to_owned(),
                col_type: "string".to_owned(),
                unit: None,
            },
        ],
        rows,
        from_ns: interval.map(|iv| iv.from_ns.to_string()),
        to_ns: interval.map(|iv| iv.to_ns.to_string()),
        resolution: None,
        truncated: false,
    }
}

/// Converts an [`ExecutedQuery`] into [`RowsData`] suitable for `microscope_visual::project`.
#[must_use]
pub fn executed_query_to_rows(res: &ExecutedQuery) -> RowsData {
    let columns = res
        .columns
        .iter()
        .map(|c| {
            let unit = if c.ty == "duration" || c.ty == "timestamp" || c.name.ends_with("_ns") {
                Some("ns".to_owned())
            } else if c.name.ends_with("_ms") {
                Some("ms".to_owned())
            } else {
                None
            };
            ColumnSpec {
                name: c.name.clone(),
                col_type: c.ty.clone(),
                unit,
            }
        })
        .collect();
    RowsData {
        columns,
        rows: res.rows.clone(),
        from_ns: res.window.as_ref().map(|w| w.from_ns.to_string()),
        to_ns: res.window.as_ref().map(|w| w.to_ns.to_string()),
        resolution: None,
        truncated: res.truncated,
    }
}

/// Builds the canonical [`Selection`] for a histogram bucket.
#[must_use]
pub fn selection_for_histogram_bucket(
    bucket: &HistogramBucketItem,
    row_index: usize,
    dataset_revision: u64,
) -> Selection {
    let unit_opt = (!bucket.unit.is_empty()).then(|| bucket.unit.clone());
    #[expect(
        clippy::cast_precision_loss,
        reason = "bucket observation count fits f64"
    )]
    let mut values = vec![SelectionValue {
        label: "observations".to_owned(),
        value: bucket.count as f64,
        unit: Some("count".to_owned()),
    }];
    if bucket.lower.is_finite() {
        values.push(SelectionValue {
            label: "lower".to_owned(),
            value: bucket.lower,
            unit: unit_opt.clone(),
        });
    }
    if bucket.upper.is_finite() {
        values.push(SelectionValue {
            label: "upper".to_owned(),
            value: bucket.upper,
            unit: unit_opt,
        });
    }
    Selection {
        dataset_revision,
        view_id: "metrics.histogram".to_owned(),
        key: bucket.label.clone(),
        caller_chain: Vec::new(),
        values,
        interval_ns: Some(bucket.interval_ns),
        actions: vec![DrillDownAction {
            id: "drill.traces".to_owned(),
            label: "Open trace waterfall for bucket".to_owned(),
            target_view: Some("traces.waterfall".to_owned()),
        }],
        title: Some(format!("{} {}", bucket.metric_name, bucket.label)),
        cell: None,
        row_index: Some(row_index),
    }
}

/// Builds the canonical [`Selection`] for a trace waterfall span.
/// Omits `drill.logs` whenever `trace_id` is absent or invalid.
#[must_use]
pub fn selection_for_span(
    span: &SpanItem,
    row_index: usize,
    scope_interval: Option<TimeIntervalNs>,
    has_profile: bool,
    dataset_revision: u64,
) -> Selection {
    let span_iv = span.interval_ns();
    let effective_iv = match (span_iv, scope_interval) {
        (Some(s), Some(w)) => intersect_intervals(s, w).or(Some(s)),
        (Some(s), None) => Some(s),
        (None, w) => w,
    };
    let mut actions = Vec::new();
    if span.has_valid_trace_id() {
        actions.push(DrillDownAction {
            id: "drill.logs".to_owned(),
            label: "Jump to trace-linked logs".to_owned(),
            target_view: Some("logs".to_owned()),
        });
    }
    if has_profile {
        actions.push(DrillDownAction {
            id: "drill.profile".to_owned(),
            label: "Jump to CPU profile samples".to_owned(),
            target_view: Some("profile.flame".to_owned()),
        });
    }
    #[expect(clippy::cast_precision_loss, reason = "span duration fits f64 display")]
    let dur_ms = (span.duration_ns as f64) / 1_000_000.0;
    let key = if !span.span_id.is_empty() {
        span.span_id.clone()
    } else if !span.trace_id.is_empty() {
        span.trace_id.clone()
    } else {
        format!("rows[{row_index}]")
    };
    Selection {
        dataset_revision,
        view_id: "traces.waterfall".to_owned(),
        key,
        caller_chain: Vec::new(),
        values: vec![SelectionValue {
            label: "duration".to_owned(),
            value: dur_ms,
            unit: Some("ms".to_owned()),
        }],
        interval_ns: effective_iv,
        actions,
        title: Some(if span.service.is_empty() {
            span.name.clone()
        } else {
            format!("{}: {}", span.service, span.name)
        }),
        cell: None,
        row_index: Some(row_index),
    }
}

/// Builds the canonical [`Selection`] for a log row.
/// Omits `drill.trace` whenever `trace_id` is absent or invalid.
#[must_use]
pub fn selection_for_log(log: &LogItem, row_index: usize, dataset_revision: u64) -> Selection {
    let mut actions = Vec::new();
    if log.has_valid_trace_id() {
        actions.push(DrillDownAction {
            id: "drill.trace".to_owned(),
            label: "Open linked trace waterfall".to_owned(),
            target_view: Some("traces.waterfall".to_owned()),
        });
    }
    let key = if log.has_valid_trace_id() {
        format!("{}:{}", log.trace_id, log.ts_ns)
    } else {
        format!("log:{}:{row_index}", log.ts_ns)
    };
    Selection {
        dataset_revision,
        view_id: "logs".to_owned(),
        key,
        caller_chain: Vec::new(),
        values: Vec::new(),
        interval_ns: TimeIntervalNs::new(log.ts_ns, log.ts_ns.saturating_add(1)),
        actions,
        title: Some(format!("[{}] {}", log.severity, log.body)),
        cell: None,
        row_index: Some(row_index),
    }
}

/// Builds the canonical [`Selection`] for a frame in a [`ProfileTree`].
#[must_use]
pub fn selection_for_profile_tree(
    tree: &ProfileTree,
    frame_index: usize,
    interval: Option<TimeIntervalNs>,
    sample_count: Option<u64>,
    view_id: &str,
    dataset_revision: u64,
) -> Option<Selection> {
    let frame = tree.frames.get(frame_index)?;
    let mut caller_chain = Vec::new();
    let mut cur = Some(frame_index);
    let mut seen = BTreeSet::new();
    while let Some(idx) = cur
        && seen.insert(idx)
    {
        let Some(node) = tree.frames.get(idx) else {
            break;
        };
        caller_chain.push(node.name.clone());
        cur = node.parent;
    }
    caller_chain.reverse();

    let unit = (!tree.unit.is_empty()).then(|| tree.unit.clone());
    let mut values = vec![
        SelectionValue {
            label: "inclusive".to_owned(),
            value: frame.inclusive,
            unit: unit.clone(),
        },
        SelectionValue {
            label: "self".to_owned(),
            value: frame.self_weight,
            unit: unit.clone(),
        },
    ];
    if let Some(base) = frame.baseline {
        values.push(SelectionValue {
            label: "delta".to_owned(),
            value: frame.inclusive - base,
            unit,
        });
    }
    if let Some(samples) = sample_count {
        #[expect(clippy::cast_precision_loss, reason = "sample count fits f64 display")]
        values.push(SelectionValue {
            label: "samples".to_owned(),
            value: samples as f64,
            unit: Some("count".to_owned()),
        });
    }
    Some(Selection {
        dataset_revision,
        view_id: view_id.to_owned(),
        key: frame.key.clone(),
        caller_chain,
        values,
        interval_ns: interval,
        actions: Vec::new(),
        title: Some(frame.name.clone()),
        cell: None,
        row_index: Some(frame_index),
    })
}

/// Builds a [`Selection`] for a generic SQL query row (e.g. `metrics` series/table).
#[must_use]
pub fn selection_for_query_row(
    view_id: &str,
    res: &ExecutedQuery,
    row_index: usize,
    interval: Option<TimeIntervalNs>,
    dataset_revision: u64,
) -> Option<Selection> {
    let row = res.rows.get(row_index)?;
    let obj = row_to_object(&res.columns, row);
    let mut values = Vec::new();
    let mut key_parts = Vec::new();
    for col in &res.columns {
        if let Some(val) = obj.get(&col.name) {
            if let Some(n) = val.as_f64()
                && col.ty != "timestamp"
            {
                values.push(SelectionValue {
                    label: col.name.clone(),
                    value: n,
                    unit: None,
                });
            } else if let Some(s) = val.as_str()
                && !s.is_empty()
                && key_parts.len() < 2
            {
                key_parts.push(sanitize_display_text(s));
            }
        }
    }
    let key = if key_parts.is_empty() {
        format!("rows[{row_index}]")
    } else {
        key_parts.join(":")
    };
    let row_ts = obj
        .get("t")
        .or_else(|| obj.get("ts"))
        .and_then(parse_timestamp_i128);
    let eff_interval =
        interval.or_else(|| row_ts.and_then(|ts| TimeIntervalNs::new(ts, ts.saturating_add(1))));
    Some(Selection {
        dataset_revision,
        view_id: view_id.to_owned(),
        key: key.clone(),
        caller_chain: Vec::new(),
        values,
        interval_ns: eff_interval,
        actions: Vec::new(),
        title: Some(key),
        cell: None,
        row_index: Some(row_index),
    })
}

/// Resolves `--select <KEY>` against histogram buckets (matching exact label,
/// numeric index, or substring; defaults to the highest-count non-empty bucket).
#[must_use]
pub fn resolve_bucket_selection_index(
    buckets: &[HistogramBucketItem],
    select: Option<&str>,
) -> Option<usize> {
    if buckets.is_empty() {
        return None;
    }
    if let Some(raw) = select.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(idx) = buckets.iter().position(|b| b.label == raw) {
            return Some(idx);
        }
        if let Ok(idx) = raw.parse::<usize>()
            && idx < buckets.len()
        {
            return Some(idx);
        }
        if let Some(idx) = buckets.iter().position(|b| b.label.contains(raw)) {
            return Some(idx);
        }
    }
    // Default to the heaviest bucket so the primary anomaly is highlighted first.
    buckets
        .iter()
        .enumerate()
        .max_by_key(|&(_, b)| b.count)
        .map(|(idx, _)| idx)
}

/// Resolves `--select <KEY>` against spans (by `span_id`, `trace_id`, `name`, or row index).
#[must_use]
pub fn resolve_span_selection_index(spans: &[SpanItem], select: Option<&str>) -> Option<usize> {
    if spans.is_empty() {
        return None;
    }
    if let Some(raw) = select.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(idx) = spans
            .iter()
            .position(|s| s.span_id == raw || s.trace_id == raw || s.name == raw)
        {
            return Some(idx);
        }
        if let Ok(idx) = raw.parse::<usize>()
            && idx < spans.len()
        {
            return Some(idx);
        }
        if let Some(idx) = spans.iter().position(|s| s.name.contains(raw)) {
            return Some(idx);
        }
    }
    Some(0)
}

/// Resolves `--select <KEY>` against logs (by `trace_id`, `span_id`, row index, or body substring).
#[must_use]
pub fn resolve_log_selection_index(logs: &[LogItem], select: Option<&str>) -> Option<usize> {
    if logs.is_empty() {
        return None;
    }
    if let Some(raw) = select.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(idx) = logs
            .iter()
            .position(|l| l.trace_id == raw || l.span_id == raw)
        {
            return Some(idx);
        }
        if let Ok(idx) = raw.parse::<usize>()
            && idx < logs.len()
        {
            return Some(idx);
        }
        if let Some(idx) = logs.iter().position(|l| l.body.contains(raw)) {
            return Some(idx);
        }
    }
    Some(0)
}

#[cfg(test)]
#[path = "cross_signal_tests.rs"]
mod tests;
