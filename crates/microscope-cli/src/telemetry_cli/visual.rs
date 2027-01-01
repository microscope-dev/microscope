//! Terminal graphical views (`--visual=inline|interactive`), cross-signal
//! drill-down controller, `service-health.json` panel rendering, and
//! non-TTY `--selection-json` emission over `microscope-visual`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Write as _;
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::Result;
use microscope_telemetry::normalizer::{TelemetryStatusSnapshot, unix_now_ns};
use microscope_visual::project::{DataResult, Projection, ROW_HEIGHT, histogram_buckets_to_rows};
use microscope_visual::selection::{Selection, TimeIntervalNs};
use microscope_visual::{
    BUILT_IN_VISUALIZERS_WASM, CompiledVisualModule, HostValue, LEVEL_HEIGHT, Palette, Payload,
    RasterImage, RasterOptions, RasterSession, ResolvedScene, ThemeMode, VisualEngine,
    encode_value, hit_at, parse_row_index, project, resolve_scene,
};

pub use super::dashboard::{
    DashboardPanelSpec, DashboardSpec, load_service_health_dashboard, render_dashboard_panel,
    run_service_health_panels,
};

use crate::present::kitty::{
    ControllerAction, EXIT_UNSUPPORTED_VISUAL, INLINE_MAX_LEVELS, InlineGeometry, InlineOutcome,
    InteractiveController, InteractiveOutcome, KeyEvent, MouseEvent, MouseKind, TerminalCaps,
    inline_tty_preflight, render_inline_to_terminal, require_visual_terminal,
    run_interactive_viewer, sanitize_terminal_text,
};

use super::cross_signal::{
    CorrelatedProfile, DEFAULT_LIVE_TAIL_CAPACITY, HistogramBucketItem, LiveTailBuffer, LogItem,
    SpanItem, executed_query_to_rows, intersect_intervals, load_correlated_profile,
    load_histogram_buckets, load_logs_for_trace, load_spans_for_bucket, logs_from_query,
    logs_to_rows, resolve_bucket_selection_index, resolve_log_selection_index,
    resolve_span_selection_index, selection_for_histogram_bucket, selection_for_log,
    selection_for_profile_tree, selection_for_query_row, selection_for_span, spans_from_query,
    spans_to_waterfall_rows, target_has_profile,
};
use super::{
    EXIT_EMPTY, EXIT_OK, ExecutedQuery, FollowStreamEvent, QueryTarget, VisualMode, execute_query,
    fetch_local_telemetry_status, follow_query,
};

const MAX_NAV_HISTORY: usize = 32;
const MAX_SEEN_LOG_KEYS: usize = 16_384;
const STATUS_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

type LogDedupKey = (i128, String, String, String, String);

fn log_dedup_key(item: &LogItem) -> LogDedupKey {
    (
        item.ts_ns,
        item.service.clone(),
        item.body.clone(),
        item.trace_id.clone(),
        item.span_id.clone(),
    )
}

/// Fails fast with exit code 2 and an actionable stderr message when `--visual`
/// is explicitly requested on a terminal that cannot render Kitty graphics.
pub fn require_visual_or_exit(mode: VisualMode) -> Result<TerminalCaps, ExitCode> {
    require_visual_terminal(mode.as_str()).map_err(|err| {
        eprintln!("{err}");
        ExitCode::from(EXIT_UNSUPPORTED_VISUAL)
    })
}

/// Builds a [`ResolvedScene`] for any built-in [`Projection`] using `views/visualizers-wasm`.
#[expect(
    clippy::too_many_arguments,
    reason = "single entry point wiring projection, options, viewport, and theme to built-in WASM visualizers"
)]
pub fn build_projection_scene(
    compiled: &CompiledVisualModule,
    projection: Projection,
    fields: &BTreeMap<String, String>,
    data: &DataResult,
    width: f64,
    offset: f64,
    height: f64,
    options: &BTreeMap<String, HostValue>,
    theme: ThemeMode,
) -> Result<Option<(ResolvedScene, Vec<usize>, f64)>, microscope_visual::Error> {
    let projected = project(
        projection, fields, data, width, offset, height, None, options,
    )?;
    if projected.row_count == 0 {
        return Ok(None);
    }
    let export_name = projection.wasm_name();
    let which = compiled.index_of(export_name).ok_or_else(|| {
        microscope_visual::Error::Module(format!("missing built-in `{export_name}` export"))
    })?;
    let palette = match theme {
        ThemeMode::Light => Palette::light(),
        ThemeMode::Dark => Palette::dark(),
    };
    let request = HostValue::Record(vec![
        ("input".to_owned(), projected.input),
        (
            "context".to_owned(),
            HostValue::Record(vec![
                ("previous".to_owned(), HostValue::Null),
                (
                    "paths".to_owned(),
                    HostValue::Record(vec![("rows".to_owned(), HostValue::Str("rows".to_owned()))]),
                ),
                ("width".to_owned(), HostValue::Num(width)),
                ("height".to_owned(), HostValue::Num(height)),
                (
                    "theme".to_owned(),
                    HostValue::Str(theme.as_str().to_owned()),
                ),
                ("palette".to_owned(), palette.to_host_value()),
                ("zones".to_owned(), HostValue::List(Vec::new())),
                ("path_offsets".to_owned(), HostValue::Record(Vec::new())),
            ]),
        ),
        (
            "state".to_owned(),
            HostValue::Record(vec![
                ("controls".to_owned(), HostValue::Record(Vec::new())),
                ("selected".to_owned(), HostValue::Null),
            ]),
        ),
    ]);
    let encoded = encode_value(&request);
    let hint = Some(projected.row_count.max(1));
    let answer = compiled.draw(which, &encoded, hint)?;
    let Payload::Drawing(drawing) = answer.payload else {
        return Ok(None);
    };
    let scene = resolve_scene(&drawing, &palette)?;
    let indices = projected
        .indices
        .into_iter()
        .filter_map(|i| usize::try_from(i).ok())
        .collect();
    Ok(Some((scene, indices, projected.total_height)))
}

/// Rasterizes a [`Projection`] into an opaque RGBA8 [`RasterImage`].
pub fn rasterize_projection(
    projection: Projection,
    fields: &BTreeMap<String, String>,
    data: &DataResult,
    options: &BTreeMap<String, HostValue>,
    theme: ThemeMode,
    geom: InlineGeometry,
) -> Result<Option<RasterImage>, microscope_visual::Error> {
    let engine = VisualEngine::new();
    let compiled = engine.compile(BUILT_IN_VISUALIZERS_WASM)?;
    let Some((scene, _, _)) = build_projection_scene(
        &compiled,
        projection,
        fields,
        data,
        geom.logical_width,
        0.0,
        geom.logical_height,
        options,
        theme,
    )?
    else {
        return Ok(None);
    };
    let mut session = RasterSession::new();
    let img = session.rasterize_scene(
        &scene,
        RasterOptions {
            scale: geom.scale,
            ..RasterOptions::default()
        },
    )?;
    Ok(Some(img))
}

/// Attempts inline Kitty rendering for any [`Projection`] + [`DataResult`].
pub fn try_render_inline_projection(
    projection: Projection,
    fields: &BTreeMap<String, String>,
    data: &DataResult,
    options: &BTreeMap<String, HostValue>,
    desired_rows: usize,
) -> Result<bool> {
    if !inline_tty_preflight() {
        return Ok(false);
    }
    let clamped_rows = desired_rows.clamp(4, INLINE_MAX_LEVELS);
    #[expect(clippy::cast_precision_loss, reason = "clamped_rows <= 22")]
    let desired_h = (clamped_rows as f64).mul_add(LEVEL_HEIGHT, 48.0);
    let outcome =
        render_inline_to_terminal(desired_h, |caps: &TerminalCaps, geom: InlineGeometry| {
            rasterize_projection(projection, fields, data, options, caps.theme, geom)
        })?;
    Ok(outcome == InlineOutcome::Rendered)
}

/// Writes a typed [`Selection`] as pretty JSON to stdout (non-TTY safe, zero escapes).
pub fn write_selection_json(selection: &Selection) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, selection)?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

/// Active view inside [`TelemetryVisualController`].
#[derive(Clone, Debug)]
pub enum TelemetryView {
    Histogram {
        buckets: Vec<HistogramBucketItem>,
        selected: usize,
    },
    Waterfall {
        spans: Vec<SpanItem>,
        selected: usize,
        scope_interval: Option<TimeIntervalNs>,
        scroll_px: f64,
    },
    Logs {
        buffer: LiveTailBuffer<LogItem>,
        selected: usize,
        scope_interval: Option<TimeIntervalNs>,
        scroll_px: f64,
    },
    Profile {
        projection: Projection,
        correlated: CorrelatedProfile,
        selected: usize,
    },
    Query {
        view_id: String,
        projection: Projection,
        query: ExecutedQuery,
        fields: BTreeMap<String, String>,
        options: BTreeMap<String, HostValue>,
        selected: usize,
        scroll_px: f64,
    },
}

/// Interactive alt-screen controller for telemetry views with cross-signal
/// drill-down (`Histogram -> Waterfall -> Logs / Profile`), live-tail
/// pause/resume, and `Esc` back-navigation history.
pub struct TelemetryVisualController {
    target: QueryTarget,
    compiled: CompiledVisualModule,
    view: TelemetryView,
    history: Vec<TelemetryView>,
    data_rev: u64,
    last_indices: Vec<usize>,
    staged_indices: BTreeMap<u64, Vec<usize>>,
    total_height: f64,
    viewport_height: f64,
    has_profile: bool,
    receiver_status: Option<TelemetryStatusSnapshot>,
    last_status_refresh: Instant,
    tail_paused: bool,
    live_rx: Option<mpsc::Receiver<LogItem>>,
    seen_log_set: BTreeSet<LogDedupKey>,
    seen_log_order: VecDeque<LogDedupKey>,
    notice: Option<String>,
}

impl TelemetryVisualController {
    pub fn new(
        target: QueryTarget,
        initial_view: TelemetryView,
    ) -> Result<Self, microscope_visual::Error> {
        let engine = VisualEngine::new();
        let compiled = engine.compile(BUILT_IN_VISUALIZERS_WASM)?;
        let has_profile = target_has_profile(&target);
        let receiver_status = fetch_local_telemetry_status(&target);
        let mut seen_log_set = BTreeSet::new();
        let mut seen_log_order = VecDeque::new();
        if let TelemetryView::Logs { buffer, .. } = &initial_view {
            for item in buffer.visible_iter() {
                let key = log_dedup_key(item);
                if seen_log_set.insert(key.clone()) {
                    seen_log_order.push_back(key);
                }
            }
        }
        Ok(Self {
            target,
            compiled,
            view: initial_view,
            history: Vec::new(),
            data_rev: 1,
            last_indices: Vec::new(),
            staged_indices: BTreeMap::new(),
            total_height: ROW_HEIGHT * 10.0,
            viewport_height: ROW_HEIGHT * 10.0,
            has_profile,
            receiver_status,
            last_status_refresh: Instant::now(),
            tail_paused: false,
            live_rx: None,
            seen_log_set,
            seen_log_order,
            notice: None,
        })
    }

    fn record_seen_log(&mut self, item: &LogItem) -> bool {
        let key = log_dedup_key(item);
        if !self.seen_log_set.insert(key.clone()) {
            return false;
        }
        self.seen_log_order.push_back(key);
        while self.seen_log_order.len() > MAX_SEEN_LOG_KEYS {
            if let Some(old) = self.seen_log_order.pop_front() {
                self.seen_log_set.remove(&old);
            }
        }
        true
    }

    fn current_view_len(&self) -> usize {
        match &self.view {
            TelemetryView::Histogram { buckets, .. } => buckets.len(),
            TelemetryView::Waterfall { spans, .. } => spans.len(),
            TelemetryView::Logs { buffer, .. } => buffer.visible_len(),
            TelemetryView::Profile { correlated, .. } => correlated.tree.frames.len(),
            TelemetryView::Query { query, .. } => query.rows.len(),
        }
    }

    pub fn attach_live_log_stream(&mut self, rx: mpsc::Receiver<LogItem>) {
        self.live_rx = Some(rx);
    }

    #[must_use]
    pub const fn view(&self) -> &TelemetryView {
        &self.view
    }

    #[must_use]
    pub const fn history_depth(&self) -> usize {
        self.history.len()
    }

    /// Returns the canonical [`Selection`] for the currently focused element,
    /// matching `--selection-json` output.
    #[must_use]
    pub fn active_selection(&self) -> Option<Selection> {
        match &self.view {
            TelemetryView::Histogram { buckets, selected } => buckets
                .get(*selected)
                .map(|b| selection_for_histogram_bucket(b, *selected, self.data_rev)),
            TelemetryView::Waterfall {
                spans,
                selected,
                scope_interval,
                ..
            } => spans.get(*selected).map(|sp| {
                selection_for_span(
                    sp,
                    *selected,
                    *scope_interval,
                    self.has_profile,
                    self.data_rev,
                )
            }),
            TelemetryView::Logs {
                buffer, selected, ..
            } => buffer
                .visible_get(*selected)
                .map(|log| selection_for_log(log, *selected, self.data_rev)),
            TelemetryView::Profile {
                projection,
                correlated,
                selected,
            } => selection_for_profile_tree(
                &correlated.tree,
                *selected,
                Some(correlated.interval_ns),
                Some(correlated.sample_count),
                &format!("profile.{}", projection.as_str()),
                self.data_rev,
            ),
            TelemetryView::Query {
                view_id,
                query,
                selected,
                ..
            } => selection_for_query_row(view_id, query, *selected, None, self.data_rev),
        }
    }

    fn push_view(&mut self, next: TelemetryView) -> ControllerAction {
        let prev = std::mem::replace(&mut self.view, next);
        self.history.push(prev);
        if self.history.len() > MAX_NAV_HISTORY {
            let _ = self.history.remove(0);
        }
        self.notice = None;
        self.data_rev = self.data_rev.saturating_add(1);
        ControllerAction::RedrawFrame
    }

    fn pop_view(&mut self) -> ControllerAction {
        let Some(prev) = self.history.pop() else {
            return ControllerAction::None;
        };
        self.view = prev;
        self.notice = None;
        self.data_rev = self.data_rev.saturating_add(1);
        ControllerAction::RedrawFrame
    }

    fn drill_from_histogram(&mut self) -> ControllerAction {
        let TelemetryView::Histogram { buckets, selected } = &self.view else {
            return ControllerAction::None;
        };
        let Some(bucket) = buckets.get(*selected).cloned() else {
            return ControllerAction::None;
        };
        match load_spans_for_bucket(
            &self.target,
            bucket.service.as_deref(),
            bucket.interval_ns,
            Some((bucket.lower, bucket.upper, bucket.unit.as_str())),
        ) {
            Ok(spans) if !spans.is_empty() => self.push_view(TelemetryView::Waterfall {
                spans,
                selected: 0,
                scope_interval: Some(bucket.interval_ns),
                scroll_px: 0.0,
            }),
            Ok(_) => {
                self.notice = Some(format!("no spans found in {}", bucket.label));
                ControllerAction::RedrawStatus
            }
            Err(e) => {
                self.notice = Some(format!("span lookup failed: {e}"));
                ControllerAction::RedrawStatus
            }
        }
    }

    fn drill_span_to_logs(&mut self) -> ControllerAction {
        let TelemetryView::Waterfall {
            spans,
            selected,
            scope_interval,
            ..
        } = &self.view
        else {
            return ControllerAction::None;
        };
        let Some(span) = spans.get(*selected).cloned() else {
            return ControllerAction::None;
        };
        if !span.has_valid_trace_id() {
            self.notice = Some("direct log link disabled: missing trace_id".to_owned());
            return ControllerAction::RedrawStatus;
        }
        let scope = *scope_interval;
        match load_logs_for_trace(&self.target, &span.trace_id, scope) {
            Ok(logs) if !logs.is_empty() => self.push_view(TelemetryView::Logs {
                buffer: LiveTailBuffer::from_initial(DEFAULT_LIVE_TAIL_CAPACITY, logs),
                selected: 0,
                scope_interval: scope,
                scroll_px: 0.0,
            }),
            Ok(_) => {
                self.notice = Some(format!("no logs linked to trace {}", span.trace_id));
                ControllerAction::RedrawStatus
            }
            Err(e) => {
                self.notice = Some(format!("log lookup failed: {e}"));
                ControllerAction::RedrawStatus
            }
        }
    }

    fn drill_to_profile(&mut self) -> ControllerAction {
        let (service, pid, tid, interval) = match &self.view {
            TelemetryView::Waterfall {
                spans,
                selected,
                scope_interval,
                ..
            } => {
                let Some(sp) = spans.get(*selected) else {
                    return ControllerAction::None;
                };
                let iv = match (sp.interval_ns(), *scope_interval) {
                    (Some(s), Some(w)) => intersect_intervals(s, w).or(Some(w)),
                    (Some(s), None) => Some(s),
                    (None, w) => w,
                };
                let Some(interval) = iv else {
                    return ControllerAction::None;
                };
                (
                    (!sp.service.is_empty()).then(|| sp.service.clone()),
                    (sp.pid > 0).then_some(sp.pid),
                    (sp.tid > 0).then_some(sp.tid),
                    interval,
                )
            }
            TelemetryView::Logs {
                buffer,
                selected,
                scope_interval,
                ..
            } => {
                let Some(log) = buffer.visible_get(*selected) else {
                    return ControllerAction::None;
                };
                let Some(interval) = (*scope_interval).or_else(|| {
                    TimeIntervalNs::new(log.ts_ns, log.ts_ns.saturating_add(1_000_000_000))
                }) else {
                    return ControllerAction::None;
                };
                (
                    (!log.service.is_empty()).then(|| log.service.clone()),
                    None,
                    None,
                    interval,
                )
            }
            _ => return ControllerAction::None,
        };

        let Some(correlated) =
            load_correlated_profile(&self.target, service.as_deref(), pid, tid, interval)
        else {
            self.notice = Some("CPU profile unavailable for this run".to_owned());
            return ControllerAction::RedrawStatus;
        };
        if correlated.sample_count == 0 || correlated.tree.frames.is_empty() {
            self.notice = Some("no matching CPU profile samples in window".to_owned());
            return ControllerAction::RedrawStatus;
        }
        self.push_view(TelemetryView::Profile {
            projection: Projection::Flame,
            correlated,
            selected: 0,
        })
    }

    fn drill_log_to_trace(&mut self) -> ControllerAction {
        let TelemetryView::Logs {
            buffer,
            selected,
            scope_interval,
            ..
        } = &self.view
        else {
            return ControllerAction::None;
        };
        let Some(log) = buffer.visible_get(*selected).cloned() else {
            return ControllerAction::None;
        };
        if !log.has_valid_trace_id() {
            self.notice = Some("direct trace link disabled: missing trace_id".to_owned());
            return ControllerAction::RedrawStatus;
        }
        let scope = *scope_interval;
        let (from_i64, to_i64) = scope.map_or((0, i64::MAX), |iv| {
            (
                i64::try_from(iv.from_ns).unwrap_or(0),
                i64::try_from(iv.to_ns).unwrap_or(i64::MAX),
            )
        });
        let sql = format!(
            "SELECT ts, duration, service, name, status, trace_id, span_id, parent_id, pid, tid \
             FROM spans WHERE trace_id = {} ORDER BY ts ASC LIMIT 500",
            super::sql_quote(&log.trace_id)
        );
        match execute_query(&self.target, &sql, from_i64, to_i64) {
            Ok(res) => {
                let spans = spans_from_query(&res, scope);
                if spans.is_empty() {
                    self.notice = Some(format!("no spans found for trace {}", log.trace_id));
                    ControllerAction::RedrawStatus
                } else {
                    self.push_view(TelemetryView::Waterfall {
                        spans,
                        selected: 0,
                        scope_interval: scope,
                        scroll_px: 0.0,
                    })
                }
            }
            Err(e) => {
                self.notice = Some(format!("trace lookup failed: {e}"));
                ControllerAction::RedrawStatus
            }
        }
    }

    fn toggle_pause(&mut self) -> ControllerAction {
        if let TelemetryView::Logs { buffer, .. } = &mut self.view {
            if let Some(summary) = buffer.toggle_pause() {
                self.tail_paused = false;
                if summary.applied > 0 {
                    self.data_rev = self.data_rev.saturating_add(1);
                    return ControllerAction::RedrawFrame;
                }
                return ControllerAction::RedrawStatus;
            }
            self.tail_paused = true;
        } else {
            self.tail_paused = !self.tail_paused;
        }
        ControllerAction::RedrawStatus
    }

    fn move_selection(&mut self, delta: isize) -> ControllerAction {
        self.notice = None;
        let len = match &self.view {
            TelemetryView::Histogram { buckets, .. } => buckets.len(),
            TelemetryView::Waterfall { spans, .. } => spans.len(),
            TelemetryView::Logs { buffer, .. } => buffer.visible_len(),
            TelemetryView::Profile { correlated, .. } => correlated.tree.frames.len(),
            TelemetryView::Query { query, .. } => query.rows.len(),
        };
        if len == 0 {
            return ControllerAction::None;
        }
        let selected_slot = match &mut self.view {
            TelemetryView::Histogram { selected, .. }
            | TelemetryView::Waterfall { selected, .. }
            | TelemetryView::Logs { selected, .. }
            | TelemetryView::Profile { selected, .. }
            | TelemetryView::Query { selected, .. } => selected,
        };
        let next = if delta >= 0 {
            selected_slot
                .saturating_add(delta.unsigned_abs())
                .min(len.saturating_sub(1))
        } else {
            selected_slot.saturating_sub(delta.unsigned_abs())
        };
        if next == *selected_slot {
            return ControllerAction::None;
        }
        *selected_slot = next;
        ControllerAction::RedrawStatus
    }

    fn scroll_by(&mut self, delta_px: f64) -> ControllerAction {
        let max_scroll = (self.total_height - self.viewport_height).max(0.0);
        let (TelemetryView::Waterfall {
            scroll_px: slot, ..
        }
        | TelemetryView::Logs {
            scroll_px: slot, ..
        }
        | TelemetryView::Query {
            scroll_px: slot, ..
        }) = &mut self.view
        else {
            return ControllerAction::None;
        };
        let next = (*slot + delta_px).clamp(0.0, max_scroll);
        if (next - *slot).abs() < 0.5 {
            return ControllerAction::None;
        }
        *slot = next;
        self.data_rev = self.data_rev.saturating_add(1);
        ControllerAction::RedrawFrame
    }

    fn receiver_badge(&self) -> String {
        let Some(snap) = &self.receiver_status else {
            return "rx: unavailable".to_owned();
        };
        let now = unix_now_ns();
        format!(
            "rx: q={} fresh={} refused={} drops={}",
            snap.queue_occupancy_label(),
            snap.freshness_label(now),
            snap.total_refused(),
            snap.total_drops(),
        )
    }

    fn view_breadcrumb(&self) -> String {
        let mut names: Vec<&str> = self.history.iter().map(view_short_name).collect();
        names.push(view_short_name(&self.view));
        names.join(" > ")
    }
}

const fn view_short_name(view: &TelemetryView) -> &'static str {
    match view {
        TelemetryView::Histogram { .. } => "histogram",
        TelemetryView::Waterfall { .. } => "waterfall",
        TelemetryView::Logs { .. } => "logs",
        TelemetryView::Profile { .. } => "profile",
        TelemetryView::Query { .. } => "metrics",
    }
}

impl InteractiveController for TelemetryVisualController {
    #[expect(
        clippy::too_many_lines,
        reason = "dispatches all five telemetry views into shared microscope-visual projections"
    )]
    fn build_scene(
        &mut self,
        job_id: u64,
        width: f64,
        height: f64,
        theme: ThemeMode,
    ) -> Result<Option<ResolvedScene>, microscope_visual::Error> {
        self.viewport_height = height;
        let empty_fields = BTreeMap::new();
        let empty_opts = BTreeMap::new();

        let (projection, fields, data, offset, options) = match &self.view {
            TelemetryView::Histogram { buckets, .. } => {
                if buckets.is_empty() {
                    return Ok(None);
                }
                let unit = buckets.first().map_or("", |b| b.unit.as_str());
                let iv = buckets.first().map(|b| b.interval_ns);
                let raw_buckets: Vec<microscope_visual::project::HistogramBucket> = buckets
                    .iter()
                    .map(|b| microscope_visual::project::HistogramBucket {
                        lower: b.lower,
                        upper: b.upper,
                        count: b.count,
                        label: b.label.clone(),
                    })
                    .collect();
                let rows = histogram_buckets_to_rows(&raw_buckets, unit, iv);
                (
                    Projection::Histogram,
                    &empty_fields,
                    DataResult::Rows(rows),
                    0.0,
                    &empty_opts,
                )
            }
            TelemetryView::Waterfall {
                spans,
                scope_interval,
                scroll_px,
                ..
            } => {
                if spans.is_empty() {
                    return Ok(None);
                }
                let rows = spans_to_waterfall_rows(spans, *scope_interval);
                (
                    Projection::Waterfall,
                    &empty_fields,
                    DataResult::Rows(rows),
                    *scroll_px,
                    &empty_opts,
                )
            }
            TelemetryView::Logs {
                buffer,
                scope_interval,
                scroll_px,
                ..
            } => {
                let items: Vec<LogItem> = buffer.visible_iter().cloned().collect();
                if items.is_empty() {
                    return Ok(None);
                }
                let rows = logs_to_rows(&items, *scope_interval);
                (
                    Projection::Logs,
                    &empty_fields,
                    DataResult::Rows(rows),
                    *scroll_px,
                    &empty_opts,
                )
            }
            TelemetryView::Profile {
                projection,
                correlated,
                ..
            } => {
                if correlated.tree.frames.is_empty() {
                    return Ok(None);
                }
                (
                    *projection,
                    &empty_fields,
                    DataResult::Tree(correlated.tree.clone()),
                    0.0,
                    &empty_opts,
                )
            }
            TelemetryView::Query {
                projection,
                query,
                fields,
                options,
                scroll_px,
                ..
            } => {
                if query.rows.is_empty() {
                    return Ok(None);
                }
                let rows = executed_query_to_rows(query);
                (
                    *projection,
                    fields,
                    DataResult::Rows(rows),
                    *scroll_px,
                    options,
                )
            }
        };

        let Some((scene, indices, total_h)) = build_projection_scene(
            &self.compiled,
            projection,
            fields,
            &data,
            width,
            offset,
            height,
            options,
            theme,
        )?
        else {
            return Ok(None);
        };
        self.total_height = total_h;
        self.staged_indices.insert(job_id, indices);
        while self.staged_indices.len() > 16 {
            let _ = self.staged_indices.pop_first();
        }
        Ok(Some(scene))
    }

    fn on_frame_activated(&mut self, job_id: u64) {
        if let Some(indices) = self.staged_indices.remove(&job_id) {
            self.last_indices = indices;
        }
        self.staged_indices.retain(|&k, _| k > job_id);
    }

    fn data_rev(&self) -> u64 {
        self.data_rev
    }

    fn on_key(&mut self, key: KeyEvent, _scene: Option<&ResolvedScene>) -> ControllerAction {
        match key {
            KeyEvent::Char('q' | 'Q') | KeyEvent::Ctrl('c') => ControllerAction::Quit,
            KeyEvent::Ctrl('z') => ControllerAction::Suspend,
            KeyEvent::Esc => self.pop_view(),
            KeyEvent::Char(' ' | 'p') => self.toggle_pause(),
            KeyEvent::Up | KeyEvent::Left => self.move_selection(-1),
            KeyEvent::Down | KeyEvent::Right => self.move_selection(1),
            KeyEvent::PageUp => self.scroll_by(-(self.viewport_height * 0.8).max(ROW_HEIGHT)),
            KeyEvent::PageDown => self.scroll_by((self.viewport_height * 0.8).max(ROW_HEIGHT)),
            KeyEvent::Enter => match &self.view {
                TelemetryView::Histogram { .. } => self.drill_from_histogram(),
                TelemetryView::Waterfall { .. } => self.drill_span_to_logs(),
                TelemetryView::Logs { .. } => self.drill_log_to_trace(),
                _ => ControllerAction::None,
            },
            KeyEvent::Char('l') => self.drill_span_to_logs(),
            KeyEvent::Char('c') => self.drill_to_profile(),
            KeyEvent::Char('t') => self.drill_log_to_trace(),
            _ => ControllerAction::None,
        }
    }

    fn on_mouse(
        &mut self,
        ev: MouseEvent,
        logical_pos: Option<(f64, f64)>,
        scene: Option<&ResolvedScene>,
    ) -> ControllerAction {
        match ev.kind {
            MouseKind::WheelUp => self.scroll_by(-(ROW_HEIGHT * 3.0)),
            MouseKind::WheelDown => self.scroll_by(ROW_HEIGHT * 3.0),
            MouseKind::Move(_) | MouseKind::Press(0) => {
                let (Some((lx, ly)), Some(sc)) = (logical_pos, scene) else {
                    return ControllerAction::None;
                };
                let Some(hit) = hit_at(sc, lx, ly) else {
                    return ControllerAction::None;
                };
                let Some(vis_row) = hit.select.as_deref().and_then(parse_row_index) else {
                    return ControllerAction::None;
                };
                let real_idx = self.last_indices.get(vis_row).copied().unwrap_or(vis_row);
                if real_idx >= self.current_view_len() {
                    return ControllerAction::None;
                }
                let selected_slot = match &mut self.view {
                    TelemetryView::Histogram { selected, .. }
                    | TelemetryView::Waterfall { selected, .. }
                    | TelemetryView::Logs { selected, .. }
                    | TelemetryView::Profile { selected, .. }
                    | TelemetryView::Query { selected, .. } => selected,
                };
                let changed = *selected_slot != real_idx;
                *selected_slot = real_idx;
                if matches!(ev.kind, MouseKind::Press(0)) {
                    return match &self.view {
                        TelemetryView::Histogram { .. } => self.drill_from_histogram(),
                        TelemetryView::Waterfall { .. } => self.drill_span_to_logs(),
                        TelemetryView::Logs { .. } => self.drill_log_to_trace(),
                        _ => ControllerAction::RedrawStatus,
                    };
                }
                if changed {
                    ControllerAction::RedrawStatus
                } else {
                    ControllerAction::None
                }
            }
            _ => ControllerAction::None,
        }
    }

    fn on_tick(&mut self) -> ControllerAction {
        let mut status_dirty = false;
        if matches!(self.target, QueryTarget::LocalUds { .. })
            && self.last_status_refresh.elapsed() >= STATUS_REFRESH_INTERVAL
        {
            self.last_status_refresh = Instant::now();
            let next = fetch_local_telemetry_status(&self.target);
            if next != self.receiver_status {
                self.receiver_status = next;
                status_dirty = true;
            }
        }

        let mut arrived = Vec::new();
        if let Some(rx) = &self.live_rx {
            while let Ok(item) = rx.try_recv() {
                arrived.push(item);
            }
        }
        let mut unique = Vec::new();
        for item in arrived {
            if self.record_seen_log(&item) {
                unique.push(item);
            }
        }
        if !unique.is_empty() {
            if let TelemetryView::Logs { buffer, .. } = &mut self.view {
                for item in unique {
                    buffer.push(item);
                }
                return if buffer.is_paused() {
                    ControllerAction::RedrawStatus
                } else {
                    self.data_rev = self.data_rev.saturating_add(1);
                    ControllerAction::RedrawFrame
                };
            }
            // Route arrivals to the most recent Logs view in history so nothing is dropped
            // while the user is temporarily drilled down into Waterfall or Profile.
            if let Some(TelemetryView::Logs { buffer, .. }) = self
                .history
                .iter_mut()
                .rev()
                .find(|v| matches!(v, TelemetryView::Logs { .. }))
            {
                for item in unique {
                    buffer.push(item);
                }
                status_dirty = true;
            }
        }
        if status_dirty {
            ControllerAction::RedrawStatus
        } else {
            ControllerAction::None
        }
    }

    fn status_lines(&self) -> (String, Option<String>) {
        let crumb = self.view_breadcrumb();
        let tail_badge = match &self.view {
            TelemetryView::Logs { buffer, .. } => buffer.status_badge(),
            _ if self.tail_paused => "PAUSED".to_owned(),
            _ => "LIVE".to_owned(),
        };
        let rx = self.receiver_badge();
        let detail = match &self.view {
            TelemetryView::Histogram { buckets, selected } => buckets.get(*selected).map_or_else(
                || "no buckets".to_owned(),
                |b| format!("{} count={}", b.label, b.count),
            ),
            TelemetryView::Waterfall {
                spans, selected, ..
            } => spans.get(*selected).map_or_else(
                || "no spans".to_owned(),
                |sp| {
                    #[expect(clippy::cast_precision_loss, reason = "duration display")]
                    let ms = (sp.duration_ns as f64) / 1_000_000.0;
                    let link_state = if sp.has_valid_trace_id() {
                        "trace=ok"
                    } else {
                        "trace=none"
                    };
                    format!("{}: {} {ms:.1}ms {link_state}", sp.service, sp.name)
                },
            ),
            TelemetryView::Logs {
                buffer, selected, ..
            } => buffer.visible_get(*selected).map_or_else(
                || "no logs".to_owned(),
                |l| format!("[{}] {}: {}", l.severity, l.service, l.body),
            ),
            TelemetryView::Profile {
                correlated,
                selected,
                ..
            } => correlated.tree.frames.get(*selected).map_or_else(
                || format!("samples={}", correlated.sample_count),
                |f| {
                    format!(
                        "{} samples={} total={:.0}ns",
                        f.name, correlated.sample_count, f.inclusive
                    )
                },
            ),
            TelemetryView::Query {
                view_id,
                query,
                selected,
                ..
            } => format!("{view_id} row {}/{}", selected + 1, query.rows.len()),
        };
        let notice_str = self
            .notice
            .as_deref()
            .map_or_else(String::new, |n| format!(" | {n}"));
        let line1 = sanitize_terminal_text(&format!(
            "[{crumb}] {tail_badge} | {detail}{notice_str} | {rx}"
        ));
        let line2 = match &self.view {
            TelemetryView::Histogram { .. } => {
                "Arrows select bucket | Enter drill traces | Space pause | q quit"
            }
            TelemetryView::Waterfall {
                spans, selected, ..
            } => {
                if spans
                    .get(*selected)
                    .is_some_and(SpanItem::has_valid_trace_id)
                {
                    "Arrows move | l/Enter logs | c cpu profile | Space pause | Esc back | q quit"
                } else {
                    "Arrows move | l logs(disabled: no trace_id) | c cpu profile | Space pause | Esc back | q quit"
                }
            }
            TelemetryView::Logs {
                buffer, selected, ..
            } => {
                if buffer
                    .visible_get(*selected)
                    .is_some_and(LogItem::has_valid_trace_id)
                {
                    "Arrows move | t/Enter trace | c cpu profile | Space pause/resume | Esc back | q quit"
                } else {
                    "Arrows move | t trace(disabled: no trace_id) | c cpu profile | Space pause/resume | Esc back | q quit"
                }
            }
            TelemetryView::Profile { .. } | TelemetryView::Query { .. } => {
                "Arrows move | Space pause | Esc back | q quit"
            }
        };
        (line1, Some(line2.to_owned()))
    }
}

/// Handles `--selection-json` or `--visual` for `microscope sql`.
pub fn handle_sql_visual_or_selection(
    target: &QueryTarget,
    window: (i64, i64),
    res: &ExecutedQuery,
    args: &super::QueryTargetArgs,
) -> Result<Option<ExitCode>> {
    if args.visual.is_none() && !args.selection_json {
        return Ok(None);
    }
    if res.rows.is_empty() {
        return if args.selection_json {
            Ok(Some(ExitCode::from(EXIT_EMPTY)))
        } else {
            Ok(None)
        };
    }
    let interval = TimeIntervalNs::new(i128::from(window.0), i128::from(window.1));
    let row_idx = args
        .select
        .as_deref()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&i| i < res.rows.len())
        .unwrap_or(0);
    if args.selection_json {
        let Some(sel) =
            selection_for_query_row(&format!("sql.{}", res.table), res, row_idx, interval, 1)
        else {
            return Ok(Some(ExitCode::from(EXIT_EMPTY)));
        };
        write_selection_json(&sel)?;
        return Ok(Some(ExitCode::from(EXIT_OK)));
    }
    if let Some(mode) = args.visual {
        let rows = executed_query_to_rows(res);
        match mode {
            VisualMode::Inline => {
                if try_render_inline_projection(
                    Projection::Table,
                    &BTreeMap::new(),
                    &DataResult::Rows(rows),
                    &BTreeMap::new(),
                    res.rows.len().clamp(6, 18),
                )? {
                    return Ok(Some(ExitCode::from(EXIT_OK)));
                }
            }
            VisualMode::Interactive => {
                if inline_tty_preflight() {
                    let mut ctrl = TelemetryVisualController::new(
                        target.clone(),
                        TelemetryView::Query {
                            view_id: format!("sql.{}", res.table),
                            projection: Projection::Table,
                            query: res.clone(),
                            fields: BTreeMap::new(),
                            options: BTreeMap::new(),
                            selected: row_idx,
                            scroll_px: 0.0,
                        },
                    )
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                    if run_interactive_viewer(&mut ctrl)? == InteractiveOutcome::Completed {
                        return Ok(Some(ExitCode::from(EXIT_OK)));
                    }
                }
            }
        }
    }
    Ok(None)
}

/// Handles `--selection-json` or `--visual` for `microscope metrics`.
/// Returns `Ok(Some(code))` when handled, or `Ok(None)` to fall back to text output.
#[expect(
    clippy::too_many_lines,
    reason = "dispatches histogram and series metrics across --selection-json, inline, and interactive views"
)]
pub fn handle_metrics_visual_or_selection(
    target: &QueryTarget,
    metric_name: Option<&str>,
    service: Option<&str>,
    window: (i64, i64),
    is_histogram: bool,
    fallback_query: Option<&ExecutedQuery>,
    args: &super::QueryTargetArgs,
) -> Result<Option<ExitCode>> {
    let (from_ns, to_ns) = window;
    let (visual, selection_json, select) =
        (args.visual, args.selection_json, args.select.as_deref());
    if visual.is_none() && !selection_json {
        return Ok(None);
    }
    let interval =
        TimeIntervalNs::new(i128::from(from_ns), i128::from(to_ns)).unwrap_or_else(|| {
            TimeIntervalNs {
                from_ns: i128::from(from_ns),
                to_ns: i128::from(from_ns).saturating_add(1),
            }
        });

    if let Some(name) = metric_name
        && is_histogram
    {
        let buckets = load_histogram_buckets(target, name, service, interval)?;
        if !buckets.is_empty() {
            let sel_idx = resolve_bucket_selection_index(&buckets, select).unwrap_or(0);
            if selection_json {
                let Some(bucket) = buckets.get(sel_idx) else {
                    return Ok(Some(ExitCode::from(EXIT_EMPTY)));
                };
                let sel = selection_for_histogram_bucket(bucket, sel_idx, 1);
                write_selection_json(&sel)?;
                return Ok(Some(ExitCode::from(EXIT_OK)));
            }
            if let Some(mode) = visual {
                let raw_buckets: Vec<microscope_visual::project::HistogramBucket> = buckets
                    .iter()
                    .map(|b| microscope_visual::project::HistogramBucket {
                        lower: b.lower,
                        upper: b.upper,
                        count: b.count,
                        label: b.label.clone(),
                    })
                    .collect();
                let unit = buckets.first().map_or("", |b| b.unit.as_str());
                let rows = histogram_buckets_to_rows(&raw_buckets, unit, Some(interval));
                match mode {
                    VisualMode::Inline => {
                        if try_render_inline_projection(
                            Projection::Histogram,
                            &BTreeMap::new(),
                            &DataResult::Rows(rows),
                            &BTreeMap::new(),
                            12,
                        )? {
                            return Ok(Some(ExitCode::from(EXIT_OK)));
                        }
                    }
                    VisualMode::Interactive => {
                        if inline_tty_preflight() {
                            let mut ctrl = TelemetryVisualController::new(
                                target.clone(),
                                TelemetryView::Histogram {
                                    buckets,
                                    selected: sel_idx,
                                },
                            )
                            .map_err(|e| anyhow::anyhow!("{e}"))?;
                            if run_interactive_viewer(&mut ctrl)? == InteractiveOutcome::Completed {
                                return Ok(Some(ExitCode::from(EXIT_OK)));
                            }
                        }
                    }
                }
            }
            return Ok(None);
        }
    }

    let Some(res) = fallback_query else {
        return Ok(None);
    };
    if res.rows.is_empty() {
        return if selection_json {
            Ok(Some(ExitCode::from(EXIT_EMPTY)))
        } else {
            Ok(None)
        };
    }

    let projection = if metric_name.is_some() {
        Projection::Line
    } else {
        Projection::Table
    };
    let row_idx = select
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&i| i < res.rows.len())
        .unwrap_or(0);
    if selection_json {
        let Some(sel) = selection_for_query_row("metrics", res, row_idx, Some(interval), 1) else {
            return Ok(Some(ExitCode::from(EXIT_EMPTY)));
        };
        write_selection_json(&sel)?;
        return Ok(Some(ExitCode::from(EXIT_OK)));
    }
    if let Some(mode) = visual {
        let rows = executed_query_to_rows(res);
        let mut fields = BTreeMap::new();
        if projection == Projection::Line
            && let Some(val_col) = res.columns.iter().find(|c| {
                matches!(
                    c.name.as_str(),
                    "avg_value" | "last_value" | "p95" | "value"
                )
            })
        {
            fields.insert("value".to_owned(), val_col.name.clone());
        }
        match mode {
            VisualMode::Inline => {
                if try_render_inline_projection(
                    projection,
                    &fields,
                    &DataResult::Rows(rows),
                    &BTreeMap::new(),
                    res.rows.len().clamp(8, 16),
                )? {
                    return Ok(Some(ExitCode::from(EXIT_OK)));
                }
            }
            VisualMode::Interactive => {
                if inline_tty_preflight() {
                    let mut ctrl = TelemetryVisualController::new(
                        target.clone(),
                        TelemetryView::Query {
                            view_id: "metrics".to_owned(),
                            projection,
                            query: res.clone(),
                            fields,
                            options: BTreeMap::new(),
                            selected: row_idx,
                            scroll_px: 0.0,
                        },
                    )
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                    if run_interactive_viewer(&mut ctrl)? == InteractiveOutcome::Completed {
                        return Ok(Some(ExitCode::from(EXIT_OK)));
                    }
                }
            }
        }
    }
    Ok(None)
}

/// Handles `--selection-json` or `--visual` for `microscope traces`.
pub fn handle_traces_visual_or_selection(
    target: &QueryTarget,
    from_ns: i64,
    to_ns: i64,
    res: &ExecutedQuery,
    visual: Option<VisualMode>,
    selection_json: bool,
    select: Option<&str>,
) -> Result<Option<ExitCode>> {
    if visual.is_none() && !selection_json {
        return Ok(None);
    }
    let interval = TimeIntervalNs::new(i128::from(from_ns), i128::from(to_ns));
    let spans = spans_from_query(res, interval);
    if spans.is_empty() {
        return if selection_json {
            Ok(Some(ExitCode::from(EXIT_EMPTY)))
        } else {
            Ok(None)
        };
    }
    let sel_idx = resolve_span_selection_index(&spans, select).unwrap_or(0);
    if selection_json {
        let Some(span) = spans.get(sel_idx) else {
            return Ok(Some(ExitCode::from(EXIT_EMPTY)));
        };
        let sel = selection_for_span(span, sel_idx, interval, target_has_profile(target), 1);
        write_selection_json(&sel)?;
        return Ok(Some(ExitCode::from(EXIT_OK)));
    }
    if let Some(mode) = visual {
        let rows = spans_to_waterfall_rows(&spans, interval);
        match mode {
            VisualMode::Inline => {
                if try_render_inline_projection(
                    Projection::Waterfall,
                    &BTreeMap::new(),
                    &DataResult::Rows(rows),
                    &BTreeMap::new(),
                    spans.len().clamp(6, 18),
                )? {
                    return Ok(Some(ExitCode::from(EXIT_OK)));
                }
            }
            VisualMode::Interactive => {
                if inline_tty_preflight() {
                    let mut ctrl = TelemetryVisualController::new(
                        target.clone(),
                        TelemetryView::Waterfall {
                            spans,
                            selected: sel_idx,
                            scope_interval: interval,
                            scroll_px: 0.0,
                        },
                    )
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                    if run_interactive_viewer(&mut ctrl)? == InteractiveOutcome::Completed {
                        return Ok(Some(ExitCode::from(EXIT_OK)));
                    }
                }
            }
        }
    }
    Ok(None)
}

/// Handles `--selection-json` or `--visual` for `microscope logs`.
#[expect(
    clippy::too_many_lines,
    reason = "dispatches logs across --selection-json, inline, and interactive live-tail follow modes"
)]
pub fn handle_logs_visual_or_selection(
    target: &QueryTarget,
    window: (i64, i64),
    res: &ExecutedQuery,
    follow_sql: Option<&str>,
    args: &super::QueryTargetArgs,
) -> Result<Option<ExitCode>> {
    let (from_ns, to_ns) = window;
    let (visual, selection_json, select) =
        (args.visual, args.selection_json, args.select.as_deref());
    if visual.is_none() && !selection_json {
        return Ok(None);
    }
    let interval = TimeIntervalNs::new(i128::from(from_ns), i128::from(to_ns));
    let logs = logs_from_query(res, interval);
    if logs.is_empty() && follow_sql.is_none() {
        return if selection_json {
            Ok(Some(ExitCode::from(EXIT_EMPTY)))
        } else {
            Ok(None)
        };
    }
    let sel_idx = resolve_log_selection_index(&logs, select).unwrap_or(0);
    if selection_json {
        let Some(log) = logs.get(sel_idx) else {
            return Ok(Some(ExitCode::from(EXIT_EMPTY)));
        };
        let sel = selection_for_log(log, sel_idx, 1);
        write_selection_json(&sel)?;
        return Ok(Some(ExitCode::from(EXIT_OK)));
    }
    if let Some(mode) = visual {
        let rows = logs_to_rows(&logs, interval);
        match mode {
            VisualMode::Inline => {
                if try_render_inline_projection(
                    Projection::Logs,
                    &BTreeMap::new(),
                    &DataResult::Rows(rows),
                    &BTreeMap::new(),
                    logs.len().clamp(6, 18),
                )? {
                    return Ok(Some(ExitCode::from(EXIT_OK)));
                }
            }
            VisualMode::Interactive => {
                if inline_tty_preflight() {
                    let max_initial_ts = logs
                        .iter()
                        .map(|l| l.ts_ns)
                        .max()
                        .and_then(|ns| i64::try_from(ns).ok());
                    let mut ctrl = TelemetryVisualController::new(
                        target.clone(),
                        TelemetryView::Logs {
                            buffer: LiveTailBuffer::from_initial(DEFAULT_LIVE_TAIL_CAPACITY, logs),
                            selected: sel_idx,
                            scope_interval: interval,
                            scroll_px: 0.0,
                        },
                    )
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                    if let Some(sql) = follow_sql {
                        let follow_from_ns = max_initial_ts.unwrap_or(from_ns);
                        let (tx, rx) = mpsc::channel::<LogItem>();
                        let follow_target = target.clone();
                        let sql_owned = sql.to_owned();
                        let _ = std::thread::Builder::new()
                            .name("microscope-logs-tail".to_owned())
                            .spawn(move || {
                                let mut cols = Vec::new();
                                let _ = follow_query(
                                    &follow_target,
                                    &sql_owned,
                                    follow_from_ns,
                                    |ev| {
                                        match ev {
                                            FollowStreamEvent::Meta(m) => cols = m.columns,
                                            FollowStreamEvent::Row(values) => {
                                                let tmp = ExecutedQuery {
                                                    engine: String::new(),
                                                    table: "logs".to_owned(),
                                                    window: None,
                                                    columns: cols.clone(),
                                                    rows: vec![values],
                                                    truncated: false,
                                                };
                                                for item in logs_from_query(&tmp, None) {
                                                    if tx.send(item).is_err() {
                                                        return Ok(false);
                                                    }
                                                }
                                            }
                                        }
                                        Ok(true)
                                    },
                                );
                            });
                        ctrl.attach_live_log_stream(rx);
                    }
                    if run_interactive_viewer(&mut ctrl)? == InteractiveOutcome::Completed {
                        return Ok(Some(ExitCode::from(EXIT_OK)));
                    }
                }
            }
        }
    }
    Ok(None)
}
