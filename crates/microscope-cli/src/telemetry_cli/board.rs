//! Scrollable multi-panel terminal dashboard controller (`DashboardController`).
//!
//! Renders full production and local dashboards on a responsive 12-column virtual
//! canvas with viewport culling, a `<= 48 MiB` LRU panel pixmap cache, progressive
//! skeleton/stale/error chrome, synchronized cross-panel hover time hairline,
//! web-parity [`BoardFocus`] cross-filtering, restart-surviving [`RunWatcher`]
//! hot-swap, and `Enter`/`Esc` full-pane single-panel zoom.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::Result;
use microscope_telemetry::normalizer::unix_now_ns;
use microscope_visual::project::{DataResult, Projection};
use microscope_visual::selection::TimeIntervalNs;
use microscope_visual::{
    BUILT_IN_VISUALIZERS_WASM, CompiledVisualModule, CompositeFrame, RasterImage, RasterOptions,
    RasterSession, ResolvedScene, ThemeMode, VisualEngine, hit_at, parse_row_index,
};

use crate::present::kitty::{
    ControllerAction, InteractiveController, InteractiveFrame, InteractiveOptions,
    InteractiveOutcome, KeyEvent, MouseEvent, MouseKind, RenderKey,
    run_interactive_viewer_with_options,
};
use crate::sys::WakeWriter;

use super::board_chrome::{
    BoardPalette, MAX_PANEL_CACHE_BYTES, PanelCache, PanelCacheKey, PanelLoadState, PanelSlot,
    build_waiting_frame, push_card_chrome, push_scrollbar,
};
use super::board_focus::{
    BoardFocus, apply_profile_focus, apply_sql_focus, narrow_executed_query, pick_from_row,
};
use super::board_layout::{BoardLayout, CardRect, layout_board};
use super::board_query::{PanelData, QueryFailure, QueryKey, QueryPool};
use super::cross_signal::{
    DEFAULT_LIVE_TAIL_CAPACITY, LiveTailBuffer, executed_query_to_rows, logs_from_query,
    logs_to_rows, spans_from_query, spans_to_waterfall_rows,
};
use super::dashboard::{
    DashboardPanelSpec, DashboardSpec, adapt_dashboard_buckets, parse_and_validate_dashboard,
};
use super::run_watcher::{RunLifecycle, RunSourceMode, RunWatcher, RunWatcherState};
use super::visual::{TelemetryView, TelemetryVisualController, build_projection_scene};
use super::{QueryTarget, parse_compound_duration_ns};

const SCROLL_STEP_PX: f64 = 72.0;

const WINDOW_PRESETS: &[(&str, i64)] = &[
    ("5m", 5 * 60),
    ("15m", 15 * 60),
    ("30m", 30 * 60),
    ("1h", 60 * 60),
    ("6h", 6 * 3_600),
    ("24h", 24 * 3_600),
    ("7d", 7 * 86_400),
];

/// Auto-refresh policy parsed from `--refresh`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RefreshPolicy {
    /// Automatic range-adaptive cadence (`2s` local live, `5s..5m` hosted).
    #[default]
    Auto,
    /// Auto-refresh disabled (`--refresh off`).
    Off,
    /// Fixed interval override.
    Interval(Duration),
}

/// Parses `--refresh <DURATION|off>` into a [`RefreshPolicy`].
pub fn parse_refresh_policy(raw: Option<&str>) -> Result<RefreshPolicy> {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(RefreshPolicy::Auto);
    };
    if val.eq_ignore_ascii_case("off") || val.eq_ignore_ascii_case("none") || val == "0" {
        return Ok(RefreshPolicy::Off);
    }
    let ns = parse_compound_duration_ns(val)?;
    let ms = u64::try_from(ns / 1_000_000).unwrap_or(1_000).max(500);
    Ok(RefreshPolicy::Interval(Duration::from_millis(ms)))
}

/// Computes the auto-refresh cadence for the current window and source mode.
#[must_use]
pub const fn auto_refresh_cadence(is_local_live: bool, range_secs: i64) -> Duration {
    if is_local_live {
        return Duration::from_secs(2);
    }
    if range_secs <= 15 * 60 {
        Duration::from_secs(5)
    } else if range_secs <= 3_600 {
        Duration::from_secs(10)
    } else if range_secs <= 6 * 3_600 {
        Duration::from_secs(30)
    } else if range_secs <= 24 * 3_600 {
        Duration::from_secs(60)
    } else {
        Duration::from_secs(300)
    }
}

/// Optional bridge when [`DashboardController`] runs in-process inside
/// `microscope run --visual=interactive`.
#[derive(Clone, Debug)]
pub struct EmbeddedRunControl {
    pub stop_child: Arc<AtomicBool>,
    pub child_running: Arc<AtomicBool>,
    pub close_ui: Arc<AtomicBool>,
}

/// Configuration for [`DashboardController`].
#[derive(Clone, Debug)]
pub struct DashboardControllerOptions {
    pub spec: DashboardSpec,
    /// `true` when the user explicitly passed a dashboard ID/file; `false` allows
    /// adaptive local defaults and inheriting `dashboard_path` from live runs.
    pub explicit_source: bool,
    pub source_mode: RunSourceMode,
    pub service: Option<String>,
    pub fixed_window: Option<(i64, i64)>,
    pub initial_preset_idx: usize,
    pub refresh_policy: RefreshPolicy,
    pub scale_override: Option<u8>,
    pub embedded_run: Option<EmbeddedRunControl>,
}

struct ExpandedState {
    panel_idx: usize,
    controller: TelemetryVisualController,
    saved_scroll_y: f64,
    output_pane: bool,
}

#[derive(Clone, Copy, Debug, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "compact independent interactive mode toggle flags"
)]
struct BoardFlags {
    explicit_source: bool,
    refresh_paused: bool,
    compare_prev: bool,
    search_mode: bool,
}

/// Interactive scrollable multi-panel terminal dashboard controller.
pub struct DashboardController {
    base_spec: DashboardSpec,
    flags: BoardFlags,
    loaded_dashboard_path: Option<PathBuf>,
    source_mode: RunSourceMode,
    watcher: Option<RunWatcher>,
    watcher_state: RunWatcherState,
    pool: Option<QueryPool>,
    compiled: CompiledVisualModule,
    panel_raster: RasterSession,
    cache: PanelCache,

    panels: Vec<PanelSlot>,
    layout: BoardLayout,
    last_render_key: Option<RenderKey>,
    scroll_y: f64,
    focused_idx: usize,
    data_rev: u64,
    focus: BoardFocus,
    focus_rev: u64,

    service: Option<String>,
    fixed_window: Option<(i64, i64)>,
    preset_idx: usize,
    window_offset_ns: i64,
    refresh_policy: RefreshPolicy,
    last_refresh: Instant,

    hovered_panel: Option<usize>,
    hovered_tooltip: Option<String>,
    hovered_time_ns: Option<i128>,
    search_query: String,
    notice: Option<String>,

    expanded: Option<ExpandedState>,
    embedded_run: Option<EmbeddedRunControl>,
}

impl DashboardController {
    /// Creates a new [`DashboardController`] compiling `views/visualizers-wasm` once.
    pub fn new(opts: DashboardControllerOptions) -> Result<Self, microscope_visual::Error> {
        let engine = VisualEngine::new();
        let compiled = engine.compile(BUILT_IN_VISUALIZERS_WASM)?;
        let watcher = RunWatcher::new(opts.source_mode.clone(), None);
        let watcher_state = watcher.snapshot();
        let panels = build_panel_slots(&opts.spec, &watcher_state.lifecycle, opts.explicit_source);
        let layout = layout_board(
            &panels.iter().map(|s| s.spec.clone()).collect::<Vec<_>>(),
            1_280.0,
            720.0,
        );

        Ok(Self {
            base_spec: opts.spec,
            flags: BoardFlags {
                explicit_source: opts.explicit_source,
                refresh_paused: false,
                compare_prev: false,
                search_mode: false,
            },
            loaded_dashboard_path: None,
            source_mode: opts.source_mode,
            watcher: Some(watcher),
            watcher_state,
            pool: None,
            compiled,
            panel_raster: RasterSession::new(),
            cache: PanelCache::new(MAX_PANEL_CACHE_BYTES),
            panels,
            layout,
            last_render_key: None,
            scroll_y: 0.0,
            focused_idx: 0,
            data_rev: 1,
            focus: BoardFocus::default(),
            focus_rev: 0,
            service: opts.service,
            fixed_window: opts.fixed_window,
            preset_idx: opts
                .initial_preset_idx
                .min(WINDOW_PRESETS.len().saturating_sub(1)),
            window_offset_ns: 0,
            refresh_policy: opts.refresh_policy,
            last_refresh: Instant::now(),
            hovered_panel: None,
            hovered_tooltip: None,
            hovered_time_ns: None,
            search_query: String::new(),
            notice: None,
            expanded: None,
            embedded_run: opts.embedded_run,
        })
    }

    /// Runs this controller inside the Kitty interactive viewer with RTT-adaptive scaling.
    pub fn run_interactive(
        &mut self,
        scale_override: Option<u8>,
    ) -> std::io::Result<InteractiveOutcome> {
        run_interactive_viewer_with_options(
            self,
            InteractiveOptions {
                scale_override,
                ..InteractiveOptions::default()
            },
        )
    }

    fn current_window(&self) -> (i64, i64) {
        if let Some((from, to)) = self.fixed_window {
            let from_s = from.saturating_add(self.window_offset_ns);
            let to_s = to.saturating_add(self.window_offset_ns);
            return (from_s, to_s.max(from_s.saturating_add(1)));
        }
        let secs = WINDOW_PRESETS
            .get(self.preset_idx)
            .map_or(3_600, |&(_, s)| s);
        let dur_ns = secs.saturating_mul(1_000_000_000);
        let now = unix_now_ns();
        let to_ns = now.saturating_add(self.window_offset_ns).min(now);
        let from_ns = to_ns.saturating_sub(dur_ns);
        (from_ns, to_ns)
    }

    fn window_label(&self) -> String {
        if let Some((from, to)) = self.fixed_window {
            let secs = (to.saturating_sub(from)) / 1_000_000_000;
            return format!("{secs}s window");
        }
        let label = WINDOW_PRESETS
            .get(self.preset_idx)
            .map_or("1h", |&(name, _)| name);
        if self.window_offset_ns == 0 {
            format!("last {label}")
        } else {
            let shift_mins = self.window_offset_ns.abs() / 60_000_000_000;
            format!("{label} (-{shift_mins}m)")
        }
    }

    fn active_cadence(&self) -> Option<Duration> {
        if self.flags.refresh_paused {
            return None;
        }
        match self.refresh_policy {
            RefreshPolicy::Off => return None,
            RefreshPolicy::Interval(d) => return Some(d),
            RefreshPolicy::Auto => {}
        }
        if matches!(
            self.watcher_state.lifecycle,
            RunLifecycle::Waiting | RunLifecycle::Ended { .. }
        ) {
            return None;
        }
        let (from, to) = self.current_window();
        let range_secs = (to.saturating_sub(from) / 1_000_000_000).max(1);
        Some(auto_refresh_cadence(
            self.watcher_state.lifecycle.is_live_local(),
            range_secs,
        ))
    }

    const fn bump_rev(&mut self) {
        self.data_rev = self.data_rev.saturating_add(1);
    }

    fn panel_specs(&self) -> Vec<DashboardPanelSpec> {
        self.panels.iter().map(|p| p.spec.clone()).collect()
    }

    fn mark_all_stale(&mut self) {
        for slot in &mut self.panels {
            match &mut slot.state {
                PanelLoadState::Ready { stale, .. } | PanelLoadState::Empty { stale } => {
                    *stale = true;
                }
                PanelLoadState::Loading | PanelLoadState::Error(_) => {}
            }
        }
    }

    fn effective_query_window(&self, is_local: bool) -> (i64, i64) {
        let base = self.current_window();
        if is_local
            && self.fixed_window.is_none()
            && self.window_offset_ns == 0
            && self.preset_idx == 3
        {
            (0, unix_now_ns().saturating_add(60_000_000_000))
        } else {
            base
        }
    }

    fn dispatch_queries(&mut self, mark_stale: bool) {
        let Some(target) = self.watcher_state.lifecycle.target().cloned() else {
            return;
        };
        if self.pool.is_none() {
            return;
        }
        if mark_stale {
            self.mark_all_stale();
        }
        let is_local = matches!(
            target,
            QueryTarget::LocalUds { .. } | QueryTarget::LocalDuckDb { .. }
        );
        let effective_window = self.effective_query_window(is_local);
        let base_interval = TimeIntervalNs::new(
            i128::from(effective_window.0),
            i128::from(effective_window.1),
        )
        .unwrap_or_else(|| TimeIntervalNs {
            from_ns: i128::from(effective_window.0),
            to_ns: i128::from(effective_window.0).saturating_add(1),
        });
        let dur_opt = is_local
            .then(|| i128::from(effective_window.1).saturating_sub(i128::from(effective_window.0)));
        let compare_dir = self
            .flags
            .compare_prev
            .then(|| self.watcher_state.prev_run_dir.clone())
            .flatten();

        let Some(pool) = &mut self.pool else {
            return;
        };
        let gen_id = pool.begin_generation();
        self.last_refresh = Instant::now();

        for slot in &mut self.panels {
            submit_slot_query(
                slot,
                pool,
                gen_id,
                &target,
                is_local,
                effective_window,
                base_interval,
                dur_opt,
                self.service.as_deref(),
                &self.focus,
                compare_dir.as_ref(),
            );
        }
    }

    fn drain_query_completions(&mut self) -> bool {
        let Some(pool) = &mut self.pool else {
            return false;
        };
        let completions = pool.drain_completions();
        if completions.is_empty() {
            return false;
        }
        let mut changed = false;
        for done in completions {
            for slot in &mut self.panels {
                if slot.query_key.as_ref() != Some(&done.key) {
                    continue;
                }
                match &done.result {
                    Ok(PanelData::Empty) => {
                        slot.state = PanelLoadState::Empty { stale: false };
                    }
                    Ok(data) => {
                        let next_rev = match &slot.state {
                            PanelLoadState::Ready { rev, .. } => rev.saturating_add(1),
                            _ => 1,
                        };
                        slot.state = PanelLoadState::Ready {
                            data: Box::new(data.clone()),
                            stale: false,
                            rev: next_rev,
                        };
                    }
                    Err(QueryFailure::FatalAuth(msg)) => {
                        slot.state = PanelLoadState::Error(msg.clone());
                        self.notice = Some(format!("Auth/server error: {msg}"));
                    }
                    Err(QueryFailure::RateLimited { message, .. }) => {
                        self.notice = Some(format!("Rate limited (backing off): {message}"));
                    }
                    Err(QueryFailure::Transient(msg)) => {
                        if !matches!(slot.state, PanelLoadState::Ready { .. }) {
                            slot.state = PanelLoadState::Error(msg.clone());
                        }
                    }
                }
                changed = true;
            }
        }
        if let Some(fatal) = self.pool.as_ref().and_then(QueryPool::fatal_error) {
            let fatal_msg = fatal.to_owned();
            for slot in &mut self.panels {
                if matches!(slot.state, PanelLoadState::Loading) {
                    slot.state = PanelLoadState::Error(fatal_msg.clone());
                }
            }
        }
        if changed {
            self.bump_rev();
        }
        changed
    }

    fn sync_watcher(&mut self) -> bool {
        let Some(watcher) = &self.watcher else {
            return false;
        };
        let next = watcher.snapshot();
        let prev_gen = self.watcher_state.generation;
        let prev_is_live = self.watcher_state.lifecycle.is_live_local();
        let prev_sig_keys: Vec<String> = self
            .watcher_state
            .lifecycle
            .status_snapshot()
            .map(|s| s.signal_freshness_ns.keys().cloned().collect())
            .unwrap_or_default();
        let next_sig_keys: Vec<String> = next
            .lifecycle
            .status_snapshot()
            .map(|s| s.signal_freshness_ns.keys().cloned().collect())
            .unwrap_or_default();
        let next_dash_path = next.lifecycle.dashboard_path().map(Path::to_path_buf);

        let gen_changed = next.generation != prev_gen;
        let sigs_changed = prev_sig_keys != next_sig_keys;
        let dash_changed = !self.flags.explicit_source
            && next_dash_path.is_some()
            && next_dash_path != self.loaded_dashboard_path;

        if !gen_changed && !sigs_changed && !dash_changed {
            self.watcher_state = next;
            return false;
        }

        let was_waiting = matches!(self.watcher_state.lifecycle, RunLifecycle::Waiting);
        let fell_back_to_ended =
            prev_is_live && matches!(next.lifecycle, RunLifecycle::Ended { .. });
        let hot_swapped = gen_changed && !was_waiting && !fell_back_to_ended;

        self.watcher_state = next;

        if dash_changed
            && let Some(path) = next_dash_path
            && let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(spec) = parse_and_validate_dashboard(&raw)
        {
            self.loaded_dashboard_path = Some(path);
            self.base_spec = spec;
            self.panels = build_panel_slots(&self.base_spec, &self.watcher_state.lifecycle, true);
            self.focused_idx = self.focused_idx.min(self.panels.len().saturating_sub(1));
            self.expanded = None;
            self.cache.clear();
            self.dispatch_queries(false);
            self.bump_rev();
            return true;
        }

        if sigs_changed && !self.flags.explicit_source && self.loaded_dashboard_path.is_none() {
            let new_slots =
                build_panel_slots(&self.base_spec, &self.watcher_state.lifecycle, false);
            let old_ids: Vec<&str> = self.panels.iter().map(|s| s.spec.id.as_str()).collect();
            let new_ids: Vec<&str> = new_slots.iter().map(|s| s.spec.id.as_str()).collect();
            if old_ids != new_ids {
                let mut existing: BTreeMap<String, PanelSlot> = self
                    .panels
                    .drain(..)
                    .map(|s| (s.spec.id.clone(), s))
                    .collect();
                self.panels = new_slots
                    .into_iter()
                    .map(|slot| existing.remove(&slot.spec.id).unwrap_or(slot))
                    .collect();
                self.focused_idx = self.focused_idx.min(self.panels.len().saturating_sub(1));
                self.expanded = None;
                self.cache.clear();
                self.dispatch_queries(false);
                self.bump_rev();
                return true;
            }
        }

        if fell_back_to_ended {
            self.notice = Some(format!(
                "Run {} stopped; viewing frozen telemetry.duckdb (waiting for next run)",
                self.watcher_state.lifecycle.run_id().unwrap_or("local")
            ));
            self.expanded = None;
            self.dispatch_queries(false);
            self.bump_rev();
            return true;
        }

        if was_waiting || hot_swapped {
            if hot_swapped {
                self.notice = Some(format!(
                    "Hot-swapped to run {} (press c to compare vs previous run)",
                    self.watcher_state.lifecycle.run_id().unwrap_or("local")
                ));
                self.expanded = None;
            }
            self.dispatch_queries(hot_swapped);
            self.bump_rev();
            return true;
        }

        false
    }

    fn expand_panel(&mut self, panel_idx: usize, output_pane: bool) -> ControllerAction {
        let Some(target) = self.watcher_state.lifecycle.target().cloned() else {
            self.notice = Some("No run attached yet".to_owned());
            return ControllerAction::RedrawStatus;
        };
        let Some(slot) = self.panels.get(panel_idx) else {
            return ControllerAction::None;
        };
        let Some(mut proj) = Projection::parse(slot.spec.view.mark()) else {
            self.notice = Some(format!("Unknown view '{}'", slot.spec.view.mark()));
            return ControllerAction::RedrawStatus;
        };
        if self.flags.compare_prev {
            proj = match proj {
                Projection::Flame => Projection::Differential,
                Projection::Functions => Projection::Comparison,
                other => other,
            };
        }
        let is_local = matches!(
            target,
            QueryTarget::LocalUds { .. } | QueryTarget::LocalDuckDb { .. }
        );
        let (from_ns, to_ns) = self.effective_query_window(is_local);
        let interval = TimeIntervalNs::new(i128::from(from_ns), i128::from(to_ns));
        let PanelLoadState::Ready { data, .. } = &slot.state else {
            self.notice = Some(format!(
                "Panel '{}' has no loaded data yet",
                slot.spec.title
            ));
            return ControllerAction::RedrawStatus;
        };
        let view = match data.as_ref() {
            PanelData::Profile(correlated) => TelemetryView::Profile {
                projection: proj,
                correlated: correlated.clone(),
                selected: 0,
            },
            PanelData::Sql(executed) => {
                let narrowed = narrow_executed_query(executed, &self.focus);
                match proj {
                    Projection::Waterfall => TelemetryView::Waterfall {
                        spans: spans_from_query(&narrowed, interval),
                        selected: 0,
                        scope_interval: interval,
                        scroll_px: 0.0,
                    },
                    Projection::Logs => TelemetryView::Logs {
                        buffer: LiveTailBuffer::from_initial(
                            DEFAULT_LIVE_TAIL_CAPACITY,
                            logs_from_query(&narrowed, interval),
                        ),
                        selected: 0,
                        scope_interval: interval,
                        scroll_px: 0.0,
                    },
                    _ => TelemetryView::Query {
                        view_id: format!("dashboard.{}", slot.spec.id),
                        projection: proj,
                        query: narrowed,
                        fields: slot.spec.view.fields(),
                        options: slot.spec.view.host_options(),
                        selected: 0,
                        scroll_px: 0.0,
                    },
                }
            }
            PanelData::Empty => {
                self.notice = Some(format!(
                    "Panel '{}' has no loaded data yet",
                    slot.spec.title
                ));
                return ControllerAction::RedrawStatus;
            }
        };

        let ctrl =
            TelemetryVisualController::new_with_compiled(target, view, self.compiled.clone());
        let saved_scroll_y = self.scroll_y;
        self.focused_idx = panel_idx;
        self.expanded = Some(ExpandedState {
            panel_idx,
            controller: ctrl,
            saved_scroll_y,
            output_pane,
        });
        self.bump_rev();
        ControllerAction::RedrawFrame
    }

    fn toggle_output_pane(&mut self) -> ControllerAction {
        if self.expanded.as_ref().is_some_and(|e| e.output_pane) {
            if let Some(exp) = self.expanded.take() {
                self.scroll_y = exp.saved_scroll_y;
            }
            self.notice = Some("Returned to dashboard".to_owned());
            self.bump_rev();
            return ControllerAction::RedrawFrame;
        }
        let logs_idx = self
            .panels
            .iter()
            .position(|p| p.spec.id == "logs")
            .or_else(|| {
                self.panels.iter().position(|p| {
                    p.spec.view.mark() == "logs" && matches!(p.state, PanelLoadState::Ready { .. })
                })
            })
            .or_else(|| {
                self.panels
                    .iter()
                    .position(|p| p.spec.view.mark() == "logs")
            });
        if let Some(logs_idx) = logs_idx {
            self.expand_panel(logs_idx, true)
        } else {
            self.notice = Some("No logs/output panel on this dashboard".to_owned());
            ControllerAction::RedrawStatus
        }
    }

    fn render_panel_into_cache(
        &mut self,
        panel_idx: usize,
        card: &CardRect,
        key: RenderKey,
    ) -> Option<Arc<RasterImage>> {
        let scale = f64::from(key.scale_x10) / 10.0;
        let body_w = (card.width - 2.0).max(24.0);
        let body_h = (card.body_height - 1.0).max(24.0);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "positive bounded dimensions"
        )]
        let w_px = (body_w * scale).round().max(1.0) as u32;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "positive bounded dimensions"
        )]
        let h_px = (body_h * scale).round().max(1.0) as u32;

        let slot = self.panels.get(panel_idx)?;
        let PanelLoadState::Ready { data, rev, .. } = &slot.state else {
            return None;
        };
        let cache_key = PanelCacheKey {
            panel_idx,
            width_px: w_px,
            height_px: h_px,
            scale_x10: key.scale_x10,
            dark_theme: key.theme == ThemeMode::Dark,
            data_rev: *rev,
            focus_rev: self.focus_rev,
            compare_prev: self.flags.compare_prev,
        };
        if let Some(hit) = self.cache.get(&cache_key) {
            return Some(Arc::clone(&hit.image));
        }

        let mut projection = Projection::parse(slot.spec.view.mark())?;
        if self.flags.compare_prev {
            projection = match projection {
                Projection::Flame => Projection::Differential,
                Projection::Functions => Projection::Comparison,
                other => other,
            };
        }
        let fields = slot.spec.view.fields();
        let options = slot.spec.view.host_options();
        let is_local = matches!(
            self.watcher_state.lifecycle,
            RunLifecycle::Live { .. } | RunLifecycle::Ended { .. }
        );
        let (from_ns, to_ns) = self.effective_query_window(is_local);
        let interval = TimeIntervalNs::new(i128::from(from_ns), i128::from(to_ns));

        let data_res = match data.as_ref() {
            PanelData::Profile(correlated) => DataResult::Tree(correlated.tree.clone()),
            PanelData::Sql(executed) => {
                let narrowed = narrow_executed_query(executed, &self.focus);
                let rows = match projection {
                    Projection::Waterfall => {
                        spans_to_waterfall_rows(&spans_from_query(&narrowed, interval), interval)
                    }
                    Projection::Logs => {
                        logs_to_rows(&logs_from_query(&narrowed, interval), interval)
                    }
                    _ => executed_query_to_rows(&narrowed),
                };
                DataResult::Rows(rows)
            }
            PanelData::Empty => return None,
        };

        let (scene, indices, _) = build_projection_scene(
            &self.compiled,
            projection,
            &fields,
            &data_res,
            body_w,
            0.0,
            body_h,
            &options,
            key.theme,
        )
        .ok()
        .flatten()?;

        let img = self
            .panel_raster
            .rasterize_scene(
                &scene,
                RasterOptions {
                    scale: f32::from(key.scale_x10) / 10.0,
                    ..RasterOptions::default()
                },
            )
            .ok()?;
        let arc = Arc::new(img);
        self.cache
            .insert(cache_key, Arc::clone(&arc), scene, indices);
        Some(arc)
    }

    fn build_board_composite(&mut self, key: RenderKey) -> CompositeFrame {
        let (vp_w, vp_h, _) = key.logical_viewport();
        let specs = self.panel_specs();
        self.layout = layout_board(&specs, vp_w, vp_h);
        self.scroll_y = self.scroll_y.clamp(0.0, self.layout.max_scroll_y);

        let pal = BoardPalette::for_theme(key.theme);
        if matches!(self.watcher_state.lifecycle, RunLifecycle::Waiting) {
            return build_waiting_frame(vp_w, vp_h, &pal);
        }

        let visible: Vec<CardRect> = self.layout.visible_cards(self.scroll_y).copied().collect();
        let mut chrome_under = Vec::new();
        let mut composite_panels = Vec::new();
        let mut chrome_over = Vec::new();

        for card in &visible {
            let idx = card.panel_idx;
            let panel_image = self.render_panel_into_cache(idx, card, key);
            let panel_time_axis = self
                .cache
                .latest_for_panel(idx)
                .and_then(|c| c.scene.time_axis);
            push_card_chrome(
                card,
                self.panels.get(idx),
                self.scroll_y,
                vp_w,
                vp_h,
                key,
                &pal,
                idx == self.focused_idx,
                self.flags.compare_prev,
                self.hovered_time_ns,
                panel_image,
                panel_time_axis,
                &mut chrome_under,
                &mut composite_panels,
                &mut chrome_over,
            );
        }

        push_scrollbar(&self.layout, self.scroll_y, &pal, &mut chrome_over);

        CompositeFrame {
            logical_width: vp_w,
            logical_height: vp_h,
            background: pal.bg,
            chrome_under,
            panels: composite_panels,
            chrome_over,
        }
    }

    fn scroll_by(&mut self, delta: f64) -> ControllerAction {
        let next = (self.scroll_y + delta).clamp(0.0, self.layout.max_scroll_y);
        if (next - self.scroll_y).abs() > 0.5 {
            self.scroll_y = next;
            self.bump_rev();
            ControllerAction::RedrawFrame
        } else {
            ControllerAction::None
        }
    }

    fn move_focus(&mut self, next_idx: usize) -> ControllerAction {
        if next_idx >= self.panels.len() {
            return ControllerAction::None;
        }
        self.focused_idx = next_idx;
        self.scroll_y = self.layout.scroll_to_card(self.scroll_y, next_idx);
        self.bump_rev();
        ControllerAction::RedrawFrame
    }

    fn step_time_window(&mut self, forward: bool) -> ControllerAction {
        let (from, to) = self.current_window();
        let step = (to.saturating_sub(from) / 2).max(60_000_000_000);
        self.window_offset_ns = if forward {
            self.window_offset_ns.saturating_add(step).min(0)
        } else {
            self.window_offset_ns.saturating_sub(step)
        };
        self.dispatch_queries(true);
        self.bump_rev();
        ControllerAction::RedrawFrame
    }

    fn handle_board_key(&mut self, key: KeyEvent) -> ControllerAction {
        if self.flags.search_mode {
            return self.handle_search_key(key);
        }
        match key {
            KeyEvent::Char('q') => ControllerAction::Quit,
            KeyEvent::Char('j') | KeyEvent::Down => self.scroll_by(SCROLL_STEP_PX),
            KeyEvent::Char('k') | KeyEvent::Up => self.scroll_by(-SCROLL_STEP_PX),
            KeyEvent::PageDown => {
                let step = (self.layout.viewport_height * 0.8).max(SCROLL_STEP_PX);
                self.scroll_by(step)
            }
            KeyEvent::PageUp => {
                let step = (self.layout.viewport_height * 0.8).max(SCROLL_STEP_PX);
                self.scroll_by(-step)
            }
            KeyEvent::Char('g') | KeyEvent::Home => self.scroll_by(-self.scroll_y),
            KeyEvent::Char('G') | KeyEvent::End => {
                self.scroll_by(self.layout.max_scroll_y - self.scroll_y)
            }
            KeyEvent::Tab => {
                if self.panels.is_empty() {
                    ControllerAction::None
                } else {
                    self.move_focus((self.focused_idx + 1) % self.panels.len())
                }
            }
            KeyEvent::BackTab => {
                if self.panels.is_empty() {
                    ControllerAction::None
                } else {
                    let prev = self
                        .focused_idx
                        .checked_sub(1)
                        .unwrap_or(self.panels.len() - 1);
                    self.move_focus(prev)
                }
            }
            KeyEvent::Char(c @ '1'..='9') => self.move_focus((c as usize) - ('1' as usize)),
            KeyEvent::Enter => self.expand_panel(self.focused_idx, false),
            KeyEvent::Esc => {
                if self.focus.is_empty() {
                    ControllerAction::None
                } else {
                    self.focus = BoardFocus::default();
                    self.focus_rev = self.focus_rev.saturating_add(1);
                    self.notice = Some("Cleared cross-panel focus".to_owned());
                    self.dispatch_queries(true);
                    self.bump_rev();
                    ControllerAction::RedrawFrame
                }
            }
            KeyEvent::Char('t') => {
                self.fixed_window = None;
                self.window_offset_ns = 0;
                self.preset_idx = (self.preset_idx + 1) % WINDOW_PRESETS.len();
                self.notice = Some(format!("Window: {}", self.window_label()));
                self.dispatch_queries(true);
                self.bump_rev();
                ControllerAction::RedrawFrame
            }
            KeyEvent::Char('[') => self.step_time_window(false),
            KeyEvent::Char(']') => self.step_time_window(true),
            KeyEvent::Char(' ' | 'p') => {
                self.flags.refresh_paused = !self.flags.refresh_paused;
                self.notice = Some(if self.flags.refresh_paused {
                    "Auto-refresh paused".to_owned()
                } else {
                    "Auto-refresh resumed".to_owned()
                });
                ControllerAction::RedrawStatus
            }
            KeyEvent::Char('r') => {
                self.notice = Some("Refreshing panels...".to_owned());
                self.dispatch_queries(true);
                self.bump_rev();
                ControllerAction::RedrawFrame
            }
            KeyEvent::Char('c') => self.toggle_compare_prev(),
            KeyEvent::Char('o') if self.embedded_run.is_some() => self.toggle_output_pane(),
            KeyEvent::Char('/') => {
                self.flags.search_mode = true;
                self.search_query.clear();
                ControllerAction::RedrawStatus
            }
            _ => ControllerAction::None,
        }
    }

    fn toggle_compare_prev(&mut self) -> ControllerAction {
        if self.watcher_state.prev_run_dir.is_none() {
            self.notice = Some("No previous local run found to compare against".to_owned());
            return ControllerAction::RedrawStatus;
        }
        self.flags.compare_prev = !self.flags.compare_prev;
        self.notice = Some(if self.flags.compare_prev {
            "Comparing profile panels against previous run (differential)".to_owned()
        } else {
            "Differential comparison off".to_owned()
        });
        self.dispatch_queries(true);
        self.bump_rev();
        ControllerAction::RedrawFrame
    }

    fn handle_search_key(&mut self, key: KeyEvent) -> ControllerAction {
        match key {
            KeyEvent::Esc => {
                self.flags.search_mode = false;
                self.search_query.clear();
                ControllerAction::RedrawStatus
            }
            KeyEvent::Enter => {
                self.flags.search_mode = false;
                let needle = self.search_query.trim().to_ascii_lowercase();
                if !needle.is_empty()
                    && let Some(idx) = self.panels.iter().position(|p| {
                        p.spec.id.to_ascii_lowercase().contains(&needle)
                            || p.spec.title.to_ascii_lowercase().contains(&needle)
                    })
                {
                    return self.move_focus(idx);
                }
                ControllerAction::RedrawStatus
            }
            KeyEvent::Backspace => {
                self.search_query.pop();
                ControllerAction::RedrawStatus
            }
            KeyEvent::Char(c) if !c.is_control() => {
                self.search_query.push(c);
                ControllerAction::RedrawStatus
            }
            _ => ControllerAction::None,
        }
    }

    fn handle_board_hover(
        &mut self,
        panel_idx: usize,
        local_x: f64,
        body_y: f64,
    ) -> ControllerAction {
        let prev_time = self.hovered_time_ns;
        let prev_tip = self.hovered_tooltip.clone();
        self.hovered_panel = Some(panel_idx);
        if body_y >= 0.0
            && let Some(cached) = self.cache.latest_for_panel(panel_idx)
        {
            let lx = (local_x - 1.0).max(0.0);
            self.hovered_tooltip = hit_at(&cached.scene, lx, body_y)
                .and_then(|h| h.title.as_deref().map(str::to_owned));
            self.hovered_time_ns = cached.scene.time_axis.and_then(|axis| {
                if axis.to_ns > axis.from_ns && cached.scene.width > 0.0 {
                    let frac = (lx / cached.scene.width).clamp(0.0, 1.0);
                    #[expect(
                        clippy::cast_precision_loss,
                        clippy::cast_possible_truncation,
                        reason = "time interpolation across panel width"
                    )]
                    let delta = ((axis.to_ns - axis.from_ns) as f64 * frac) as i128;
                    Some(axis.from_ns.saturating_add(delta))
                } else {
                    None
                }
            });
        } else {
            self.hovered_tooltip = self.panels.get(panel_idx).map(|p| p.spec.title.clone());
            self.hovered_time_ns = None;
        }
        if self.hovered_time_ns != prev_time {
            self.bump_rev();
            ControllerAction::RedrawFrame
        } else if self.hovered_tooltip != prev_tip {
            ControllerAction::RedrawStatus
        } else {
            ControllerAction::None
        }
    }

    fn handle_board_click(
        &mut self,
        panel_idx: usize,
        local_x: f64,
        body_y: f64,
    ) -> ControllerAction {
        self.focused_idx = panel_idx;
        if body_y >= 0.0
            && let Some(cached) = self.cache.latest_for_panel(panel_idx)
            && let Some(hit) = hit_at(&cached.scene, (local_x - 1.0).max(0.0), body_y)
        {
            let row_idx = hit
                .select
                .as_deref()
                .and_then(parse_row_index)
                .and_then(|i| cached.indices.get(i).copied());
            if let (Some(ridx), Some(slot)) = (row_idx, self.panels.get(panel_idx))
                && let PanelLoadState::Ready { data, .. } = &slot.state
            {
                match data.as_ref() {
                    PanelData::Sql(executed) => {
                        let narrowed = narrow_executed_query(executed, &self.focus);
                        let sql = slot.spec.sql.as_deref().unwrap_or("");
                        let next_focus = pick_from_row(&self.focus, &narrowed, ridx, sql);
                        if next_focus != self.focus {
                            self.focus = next_focus;
                            self.focus_rev = self.focus_rev.saturating_add(1);
                            self.dispatch_queries(true);
                        }
                    }
                    PanelData::Profile(correlated) => {
                        if let Some(frame) = correlated.tree.frames.get(ridx) {
                            self.focus.fn_name = Some(frame.name.clone());
                            self.focus_rev = self.focus_rev.saturating_add(1);
                            self.dispatch_queries(true);
                        }
                    }
                    PanelData::Empty => {}
                }
            }
        }
        self.bump_rev();
        ControllerAction::RedrawFrame
    }

    fn handle_board_mouse(
        &mut self,
        ev: MouseEvent,
        logical_pos: Option<(f64, f64)>,
    ) -> ControllerAction {
        match ev.kind {
            MouseKind::WheelUp => return self.scroll_by(-SCROLL_STEP_PX),
            MouseKind::WheelDown => return self.scroll_by(SCROLL_STEP_PX),
            _ => {}
        }
        let Some((vx, vy)) = logical_pos else {
            return ControllerAction::None;
        };
        let Some((card, local_x, body_y)) = self.layout.card_at(vx, vy, self.scroll_y) else {
            return ControllerAction::None;
        };
        let panel_idx = card.panel_idx;
        match ev.kind {
            MouseKind::Move(_) => self.handle_board_hover(panel_idx, local_x, body_y),
            MouseKind::Press(0) => self.handle_board_click(panel_idx, local_x, body_y),
            _ => ControllerAction::None,
        }
    }
}

impl InteractiveController for DashboardController {
    fn set_wake(&mut self, wake: WakeWriter) {
        let wake = Arc::new(wake);
        self.watcher = Some(RunWatcher::new(
            self.source_mode.clone(),
            Some(Arc::clone(&wake)),
        ));
        if let Some(w) = &self.watcher {
            self.watcher_state = w.snapshot();
        }
        self.pool = Some(QueryPool::new(Some(&wake)));
        self.dispatch_queries(false);
    }

    fn build_scene(
        &mut self,
        job_id: u64,
        width: f64,
        height: f64,
        theme: ThemeMode,
    ) -> Result<Option<ResolvedScene>, microscope_visual::Error> {
        if let Some(exp) = &mut self.expanded {
            return exp.controller.build_scene(job_id, width, height, theme);
        }
        Ok(None)
    }

    fn build_frame(
        &mut self,
        job_id: u64,
        key: RenderKey,
    ) -> Result<Option<InteractiveFrame>, microscope_visual::Error> {
        self.last_render_key = Some(key);
        if let Some(exp) = &mut self.expanded {
            let (w, h, _) = key.logical_viewport();
            return Ok(exp
                .controller
                .build_scene(job_id, w, h, key.theme)?
                .map(InteractiveFrame::Scene));
        }
        Ok(Some(InteractiveFrame::Composite(
            self.build_board_composite(key),
        )))
    }

    fn on_frame_activated(&mut self, job_id: u64) {
        if let Some(exp) = &mut self.expanded {
            exp.controller.on_frame_activated(job_id);
        }
    }

    fn data_rev(&self) -> u64 {
        self.expanded.as_ref().map_or(self.data_rev, |exp| {
            self.data_rev.saturating_add(exp.controller.data_rev())
        })
    }

    fn on_interrupt(&mut self) -> ControllerAction {
        if let Some(embedded) = &self.embedded_run
            && embedded.child_running.load(Ordering::SeqCst)
        {
            embedded.stop_child.store(true, Ordering::SeqCst);
            self.notice = Some(
                "Stopping target process... final board stays open (press q or Ctrl-C again to exit)"
                    .to_owned(),
            );
            return ControllerAction::RedrawStatus;
        }
        ControllerAction::Quit
    }

    fn on_key(&mut self, key: KeyEvent, scene: Option<&ResolvedScene>) -> ControllerAction {
        if let Some(exp) = &mut self.expanded {
            match key {
                KeyEvent::Char('q') => return ControllerAction::Quit,
                KeyEvent::Char('o') if self.embedded_run.is_some() => {
                    return self.toggle_output_pane();
                }
                KeyEvent::Esc => {
                    if exp.controller.history_depth() > 0 {
                        return exp.controller.on_key(key, scene);
                    }
                    let saved = exp.saved_scroll_y;
                    self.expanded = None;
                    self.scroll_y = saved;
                    self.bump_rev();
                    return ControllerAction::RedrawFrame;
                }
                KeyEvent::Tab | KeyEvent::BackTab => {
                    let len = self.panels.len();
                    if len <= 1 {
                        return ControllerAction::None;
                    }
                    let forward = key == KeyEvent::Tab;
                    let cur = exp.panel_idx;
                    let saved = exp.saved_scroll_y;
                    let candidate = (1..len)
                        .map(|step| {
                            if forward {
                                (cur + step) % len
                            } else {
                                (cur + len - step) % len
                            }
                        })
                        .find(|&i| {
                            self.panels
                                .get(i)
                                .is_some_and(|p| matches!(p.state, PanelLoadState::Ready { .. }))
                        });
                    let Some(target_idx) = candidate else {
                        self.notice = Some("No other panel has loaded data yet".to_owned());
                        return ControllerAction::RedrawStatus;
                    };
                    self.expanded = None;
                    let act = self.expand_panel(target_idx, false);
                    if let Some(new_exp) = &mut self.expanded {
                        new_exp.saved_scroll_y = saved;
                    }
                    return act;
                }
                other => return exp.controller.on_key(other, scene),
            }
        }
        self.handle_board_key(key)
    }

    fn on_mouse(
        &mut self,
        ev: MouseEvent,
        logical_pos: Option<(f64, f64)>,
        scene: Option<&ResolvedScene>,
    ) -> ControllerAction {
        if let Some(exp) = &mut self.expanded {
            return exp.controller.on_mouse(ev, logical_pos, scene);
        }
        self.handle_board_mouse(ev, logical_pos)
    }

    fn on_tick(&mut self) -> ControllerAction {
        if self
            .embedded_run
            .as_ref()
            .is_some_and(|e| e.close_ui.load(Ordering::SeqCst))
        {
            return ControllerAction::Quit;
        }
        let watcher_changed = self.sync_watcher();
        let queries_changed = self.drain_query_completions();
        let changed = watcher_changed || queries_changed;
        if let Some(cadence) = self.active_cadence()
            && self.last_refresh.elapsed() >= cadence
            && !self.pool.as_ref().is_some_and(QueryPool::has_in_flight)
        {
            self.dispatch_queries(false);
        }
        if let Some(exp) = &mut self.expanded {
            let sub = exp.controller.on_tick();
            if sub != ControllerAction::None {
                return sub;
            }
        }
        if changed {
            ControllerAction::RedrawFrame
        } else {
            ControllerAction::None
        }
    }

    fn status_lines(&self) -> (String, Option<String>) {
        if let Some(exp) = &self.expanded {
            let (l1, l2) = exp.controller.status_lines();
            let panel_title = self
                .panels
                .get(exp.panel_idx)
                .map_or("panel", |p| p.spec.title.as_str());
            return (
                format!("[EXPANDED: {panel_title}] {l1}"),
                Some(
                    l2.unwrap_or_else(|| "Esc back to board | Tab next panel | q quit".to_owned()),
                ),
            );
        }

        let source_tag = match &self.watcher_state.lifecycle {
            RunLifecycle::Waiting => "Waiting for local run".to_owned(),
            RunLifecycle::Live { run_id, .. } => format!("Live {run_id}"),
            RunLifecycle::Ended { run_id, .. } => format!("Ended {run_id} (DuckDB)"),
            RunLifecycle::Remote { .. } => "Remote".to_owned(),
        };
        let ready = self
            .panels
            .iter()
            .filter(|p| matches!(p.state, PanelLoadState::Ready { .. }))
            .count();
        let total = self.panels.len();

        let mut parts = vec![
            self.base_spec.title.clone(),
            source_tag,
            self.layout.tier.label().to_owned(),
            self.window_label(),
            format!("{ready}/{total} ready"),
        ];
        if let Some(focus_str) = self.focus.summary() {
            parts.push(format!("focus: {focus_str}"));
        }
        if self.flags.compare_prev {
            parts.push("DIFF vs prev".to_owned());
        }
        if self.flags.refresh_paused {
            parts.push("PAUSED".to_owned());
        }
        let line1 = parts.join(" | ");

        let line2 = if self.flags.search_mode {
            format!(
                "Jump to panel: /{}_ (Enter select, Esc cancel)",
                self.search_query
            )
        } else if let Some(tip) = &self.hovered_tooltip {
            tip.clone()
        } else if let Some(notice) = &self.notice {
            notice.clone()
        } else if self.embedded_run.is_some() {
            "Wheel/j/k scroll | Tab focus | Enter expand | o output | c diff | Ctrl-C stop target | q quit"
                .to_owned()
        } else {
            "Wheel/j/k scroll | Tab focus | Enter expand | t window | Space pause | r refresh | c diff | q quit"
                .to_owned()
        };

        (line1, Some(line2))
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "maps one dashboard panel spec into a deduplicated QueryPool submission"
)]
fn submit_slot_query(
    slot: &mut PanelSlot,
    pool: &mut QueryPool,
    gen_id: u64,
    target: &QueryTarget,
    is_local: bool,
    effective_window: (i64, i64),
    base_interval: TimeIntervalNs,
    dur_opt: Option<i128>,
    service: Option<&str>,
    focus: &BoardFocus,
    compare_dir: Option<&PathBuf>,
) {
    if slot.spec.is_profile() {
        match apply_profile_focus(service, base_interval, focus) {
            Ok((svc, iv, fn_name)) => {
                let key = QueryKey::Profile {
                    service: svc,
                    from_ns: iv.from_ns,
                    to_ns: iv.to_ns,
                    selection_fn: fn_name,
                    compare_prev: compare_dir.cloned(),
                };
                slot.query_key = Some(key.clone());
                let _ = pool.submit(gen_id, target.clone(), key);
            }
            Err(err) => {
                slot.query_key = None;
                slot.state = PanelLoadState::Error(err.to_string());
            }
        }
    } else if let Some(raw_sql) = slot.spec.sql.as_deref() {
        let adapted_sql = if is_local {
            let one = DashboardSpec {
                version: 1,
                title: String::new(),
                panels: vec![slot.spec.clone()],
            };
            let adapted = adapt_dashboard_buckets(&one, dur_opt.filter(|&d| d > 0));
            adapted
                .panels
                .into_iter()
                .next()
                .and_then(|p| p.sql)
                .unwrap_or_else(|| raw_sql.to_owned())
        } else {
            raw_sql.to_owned()
        };
        match apply_sql_focus(&adapted_sql, focus, service, effective_window) {
            Ok((sql, (f, t))) => {
                let key = QueryKey::Sql {
                    sql,
                    from_ns: f,
                    to_ns: t,
                };
                slot.query_key = Some(key.clone());
                let _ = pool.submit(gen_id, target.clone(), key);
            }
            Err(err) => {
                slot.query_key = None;
                slot.state = PanelLoadState::Error(err.to_string());
            }
        }
    } else {
        slot.query_key = None;
        slot.state = PanelLoadState::Error("panel defines neither sql nor profile".to_owned());
    }
}

fn build_panel_slots(
    spec: &DashboardSpec,
    lifecycle: &RunLifecycle,
    explicit_source: bool,
) -> Vec<PanelSlot> {
    let mut ordered = spec.panels.clone();
    if !explicit_source
        && let Some(status) = lifecycle.status_snapshot()
        && !status.signal_freshness_ns.is_empty()
    {
        let has_spans = status.signal_freshness_ns.contains_key("spans")
            || status.signal_freshness_ns.contains_key("traces");
        let has_logs = status.signal_freshness_ns.contains_key("logs");
        if !has_spans && has_logs {
            ordered.sort_by_key(|p| match p.view.mark() {
                "logs" => 0,
                "flame" | "functions" | "differential" => 1,
                _ => 2,
            });
        }
    }
    ordered
        .into_iter()
        .map(|panel| PanelSlot {
            spec: panel,
            query_key: None,
            state: PanelLoadState::Loading,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cadence_and_refresh_policy_table() {
        assert_eq!(auto_refresh_cadence(true, 3_600), Duration::from_secs(2));
        assert_eq!(auto_refresh_cadence(false, 600), Duration::from_secs(5));
        assert_eq!(auto_refresh_cadence(false, 3_600), Duration::from_secs(10));
        assert_eq!(auto_refresh_cadence(false, 21_600), Duration::from_secs(30));
        assert_eq!(auto_refresh_cadence(false, 86_400), Duration::from_secs(60));
        assert_eq!(
            auto_refresh_cadence(false, 604_800),
            Duration::from_secs(300)
        );
        assert_eq!(
            parse_refresh_policy(None).expect("none"),
            RefreshPolicy::Auto
        );
        assert_eq!(
            parse_refresh_policy(Some("off")).expect("off"),
            RefreshPolicy::Off
        );
        assert_eq!(
            parse_refresh_policy(Some("3s")).expect("3s"),
            RefreshPolicy::Interval(Duration::from_secs(3))
        );
    }
}
