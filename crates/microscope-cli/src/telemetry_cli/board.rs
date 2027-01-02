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
use microscope_visual::project::Projection;
use microscope_visual::selection::TimeIntervalNs;
use microscope_visual::{
    BUILT_IN_VISUALIZERS_WASM, CompiledVisualModule, CompositeFrame, RasterImage, RasterSession,
    ResolvedScene, ThemeMode, VisualEngine, hit_at, parse_row_index,
};

use crate::present::kitty::{
    ControllerAction, InteractiveController, InteractiveFrame, InteractiveOptions,
    InteractiveOutcome, KeyEvent, MouseEvent, MouseKind, RenderKey,
    run_interactive_viewer_with_options,
};
use crate::sys::WakeWriter;

use super::QueryTarget;
use super::board_chrome::{
    BoardPalette, BoardStatusContext, MAX_PANEL_CACHE_BYTES, PanelCache, PanelCacheKey,
    PanelLoadState, PanelSlot, build_waiting_frame, format_board_status_lines, push_card_chrome,
    push_scrollbar,
};
use super::board_focus::{BoardFocus, narrow_executed_query, pick_from_row};
use super::board_layout::{BoardLayout, CardRect, layout_board};
use super::board_query::{
    PanelData, QueryFailure, QueryPool, WINDOW_PRESETS, build_panel_slots,
    format_board_window_label, resolve_board_window, submit_slot_query,
};
pub use super::board_query::{RefreshPolicy, auto_refresh_cadence, parse_refresh_policy};
use super::board_raster::{
    PanelRasterJob, PanelRasterWorker, build_expanded_view, card_body_backing_size,
    rasterize_panel_job,
};
use super::dashboard::{DashboardPanelSpec, DashboardSpec, parse_and_validate_dashboard};
use super::run_watcher::{RunLifecycle, RunSourceMode, RunWatcher, RunWatcherState};
use super::visual::TelemetryVisualController;

/// Logical pixels scrolled per keyboard line step (`j` / `k` / `Up` / `Down`).
const KEY_SCROLL_STEP_PX: f64 = 72.0;
/// Logical pixels scrolled per mouse wheel / trackpad tick (~2 terminal rows).
const WHEEL_SCROLL_STEP_PX: f64 = 36.0;
/// Suppress hover hairline redraws briefly while actively scrolling.
const SCROLL_HOVER_QUIET_WINDOW: Duration = Duration::from_millis(180);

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
    panel_worker: Option<PanelRasterWorker>,
    compiled: CompiledVisualModule,
    panel_raster: RasterSession,
    cache: PanelCache,

    panels: Vec<PanelSlot>,
    layout: BoardLayout,
    layout_specs_rev: u64,
    layout_cached_rev: u64,
    layout_vp_bits: (u64, u64),
    last_render_key: Option<RenderKey>,
    scroll_y: f64,
    last_scroll_at: Option<Instant>,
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
            panel_worker: None,
            compiled,
            panel_raster: RasterSession::new(),
            cache: PanelCache::new(MAX_PANEL_CACHE_BYTES),
            panels,
            layout,
            layout_specs_rev: 1,
            layout_cached_rev: 1,
            layout_vp_bits: (1_280.0_f64.to_bits(), 720.0_f64.to_bits()),
            last_render_key: None,
            scroll_y: 0.0,
            last_scroll_at: None,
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
        resolve_board_window(self.fixed_window, self.preset_idx, self.window_offset_ns)
    }

    fn window_label(&self) -> String {
        format_board_window_label(self.fixed_window, self.preset_idx, self.window_offset_ns)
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

    fn ensure_layout(&mut self, vp_w: f64, vp_h: f64) {
        let vp_bits = (vp_w.to_bits(), vp_h.to_bits());
        if self.layout_cached_rev != self.layout_specs_rev || self.layout_vp_bits != vp_bits {
            let specs = self.panel_specs();
            self.layout = layout_board(&specs, vp_w, vp_h);
            self.layout_cached_rev = self.layout_specs_rev;
            self.layout_vp_bits = vp_bits;
        }
        self.scroll_y = self.scroll_y.clamp(0.0, self.layout.max_scroll_y);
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
        let mut need_redraw = false;
        let has_bg_worker = self.panel_worker.is_some();
        for done in completions {
            for slot in &mut self.panels {
                if slot.query_key.as_ref() != Some(&done.key) {
                    continue;
                }
                match &done.result {
                    Ok(PanelData::Empty) => {
                        let was_empty =
                            matches!(slot.state, PanelLoadState::Empty { stale: false });
                        slot.state = PanelLoadState::Empty { stale: false };
                        if !was_empty {
                            need_redraw = true;
                        }
                    }
                    Ok(data) => {
                        let fp = data.content_fingerprint();
                        match &mut slot.state {
                            PanelLoadState::Ready {
                                stale, fingerprint, ..
                            } if *fingerprint == fp => {
                                // Identical payload: keep cached panel pixmap warm.
                                if *stale {
                                    *stale = false;
                                    need_redraw = true;
                                }
                            }
                            PanelLoadState::Ready { rev, stale, .. } => {
                                let next_rev = rev.saturating_add(1);
                                let was_stale = *stale;
                                slot.state = PanelLoadState::Ready {
                                    data: Box::new(data.clone()),
                                    stale: false,
                                    rev: next_rev,
                                    fingerprint: fp,
                                };
                                // When the background raster worker is active, keep showing
                                // the previous cached pixmap until the new bitmap finishes
                                // rendering (unless we need to clear a stale badge).
                                if !has_bg_worker || was_stale {
                                    need_redraw = true;
                                }
                            }
                            _ => {
                                slot.state = PanelLoadState::Ready {
                                    data: Box::new(data.clone()),
                                    stale: false,
                                    rev: 1,
                                    fingerprint: fp,
                                };
                                need_redraw = true;
                            }
                        }
                    }
                    Err(QueryFailure::FatalAuth(msg)) => {
                        slot.state = PanelLoadState::Error(msg.clone());
                        self.notice = Some(format!("Auth/server error: {msg}"));
                        need_redraw = true;
                    }
                    Err(QueryFailure::RateLimited { message, .. }) => {
                        self.notice = Some(format!("Rate limited (backing off): {message}"));
                    }
                    Err(QueryFailure::Transient(msg)) => {
                        if !matches!(slot.state, PanelLoadState::Ready { .. }) {
                            slot.state = PanelLoadState::Error(msg.clone());
                            need_redraw = true;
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
                    need_redraw = true;
                }
            }
        }
        if changed && let Some(key) = self.last_render_key {
            self.enqueue_panel_rasters(key);
        }
        if need_redraw {
            self.bump_rev();
        }
        need_redraw
    }

    fn drain_panel_rasters(&mut self) -> bool {
        let Some(worker) = &mut self.panel_worker else {
            return false;
        };
        let finished = worker.drain_results();
        if finished.is_empty() {
            return false;
        }
        let mut visible_updated = false;
        for res in finished {
            let idx = res.cache_key.panel_idx;
            self.cache
                .insert(res.cache_key, res.image, res.scene, res.indices);
            if self
                .layout
                .visible_cards(self.scroll_y)
                .any(|c| c.panel_idx == idx)
            {
                visible_updated = true;
            }
        }
        if visible_updated {
            self.bump_rev();
        }
        visible_updated
    }

    fn reset_panels_and_cache(&mut self, slots: Vec<PanelSlot>) {
        self.panels = slots;
        self.layout_specs_rev = self.layout_specs_rev.saturating_add(1);
        self.focused_idx = self.focused_idx.min(self.panels.len().saturating_sub(1));
        self.expanded = None;
        self.cache.clear();
        if let Some(w) = &mut self.panel_worker {
            w.clear_pending();
        }
        self.dispatch_queries(false);
        self.bump_rev();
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
            let slots = build_panel_slots(&self.base_spec, &self.watcher_state.lifecycle, true);
            self.reset_panels_and_cache(slots);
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
                let slots = new_slots
                    .into_iter()
                    .map(|slot| existing.remove(&slot.spec.id).unwrap_or(slot))
                    .collect();
                self.reset_panels_and_cache(slots);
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
        let Some(view) = build_expanded_view(slot, data.as_ref(), proj, &self.focus, interval)
        else {
            self.notice = Some(format!(
                "Panel '{}' has no loaded data yet",
                slot.spec.title
            ));
            return ControllerAction::RedrawStatus;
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

    fn make_panel_raster_job(
        &self,
        panel_idx: usize,
        card: &CardRect,
        key: RenderKey,
        high_priority: bool,
    ) -> Option<PanelRasterJob> {
        let (body_w, body_h, w_px, h_px) = card_body_backing_size(card, key.scale_x10);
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
        if self.cache.contains(&cache_key) {
            return None;
        }

        let mut projection = Projection::parse(slot.spec.view.mark())?;
        if self.flags.compare_prev {
            projection = match projection {
                Projection::Flame => Projection::Differential,
                Projection::Functions => Projection::Comparison,
                other => other,
            };
        }
        let is_local = matches!(
            self.watcher_state.lifecycle,
            RunLifecycle::Live { .. } | RunLifecycle::Ended { .. }
        );
        let (from_ns, to_ns) = self.effective_query_window(is_local);
        let interval = TimeIntervalNs::new(i128::from(from_ns), i128::from(to_ns));

        Some(PanelRasterJob {
            cache_key,
            projection,
            fields: slot.spec.view.fields(),
            options: slot.spec.view.host_options(),
            data: data.as_ref().clone(),
            focus: self.focus.clone(),
            interval,
            body_w,
            body_h,
            theme: key.theme,
            high_priority,
        })
    }

    fn enqueue_panel_rasters(&mut self, key: RenderKey) {
        if self.panel_worker.is_none() {
            return;
        }
        let (vp_w, vp_h, _) = key.logical_viewport();
        self.ensure_layout(vp_w, vp_h);
        let visible_ids: Vec<usize> = self
            .layout
            .visible_cards(self.scroll_y)
            .map(|c| c.panel_idx)
            .collect();
        let cards = self.layout.cards.clone();

        // Queue visible panels first (high priority), then off-screen panels
        // for silent pre-warming so scrolling hits warm cached bitmaps.
        let mut jobs = Vec::new();
        for card in &cards {
            let is_vis = visible_ids.contains(&card.panel_idx);
            if let Some(job) = self.make_panel_raster_job(card.panel_idx, card, key, is_vis) {
                jobs.push(job);
            }
        }
        if let Some(worker) = &mut self.panel_worker {
            for job in jobs {
                worker.submit(job);
            }
        }
    }

    fn resolve_panel_image(
        &mut self,
        panel_idx: usize,
        card: &CardRect,
        key: RenderKey,
    ) -> Option<Arc<RasterImage>> {
        let (_, _, w_px, h_px) = card_body_backing_size(card, key.scale_x10);
        let slot = self.panels.get(panel_idx)?;
        let PanelLoadState::Ready { rev, .. } = &slot.state else {
            return None;
        };
        let dark_theme = key.theme == ThemeMode::Dark;
        let cache_key = PanelCacheKey {
            panel_idx,
            width_px: w_px,
            height_px: h_px,
            scale_x10: key.scale_x10,
            dark_theme,
            data_rev: *rev,
            focus_rev: self.focus_rev,
            compare_prev: self.flags.compare_prev,
        };
        if let Some(hit) = self.cache.get(&cache_key) {
            return Some(Arc::clone(&hit.image));
        }

        if self.panel_worker.is_some() {
            // Non-blocking stale-while-revalidate: blit the previous same-sized
            // cached pixmap immediately while the background worker renders the
            // new revision off-thread.
            return self
                .cache
                .latest_for_panel_matching_size(panel_idx, w_px, h_px, key.scale_x10, dark_theme)
                .map(|c| Arc::clone(&c.image));
        }

        // Synchronous fallback when `set_wake` was never called (unit tests).
        let job = self.make_panel_raster_job(panel_idx, card, key, true)?;
        let res = rasterize_panel_job(&self.compiled, &mut self.panel_raster, &job)?;
        let img = Arc::clone(&res.image);
        self.cache
            .insert(res.cache_key, res.image, res.scene, res.indices);
        Some(img)
    }

    fn build_board_composite(&mut self, key: RenderKey) -> CompositeFrame {
        let (vp_w, vp_h, _) = key.logical_viewport();
        self.ensure_layout(vp_w, vp_h);

        let pal = BoardPalette::for_theme(key.theme);
        if matches!(self.watcher_state.lifecycle, RunLifecycle::Waiting) {
            return build_waiting_frame(vp_w, vp_h, &pal);
        }

        self.enqueue_panel_rasters(key);

        let visible: Vec<CardRect> = self.layout.visible_cards(self.scroll_y).copied().collect();
        let mut chrome_under = Vec::new();
        let mut composite_panels = Vec::new();
        let mut chrome_over = Vec::new();

        for card in &visible {
            let idx = card.panel_idx;
            let panel_image = self.resolve_panel_image(idx, card, key);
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
        self.last_scroll_at = Some(Instant::now());
        if (next - self.scroll_y).abs() > 0.5 {
            self.scroll_y = next;
            // Clear cross-panel hover hairline while scrolling so pointer jitter
            // never fights scroll frames.
            self.hovered_time_ns = None;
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
            KeyEvent::Char('j') | KeyEvent::Down => self.scroll_by(KEY_SCROLL_STEP_PX),
            KeyEvent::Char('k') | KeyEvent::Up => self.scroll_by(-KEY_SCROLL_STEP_PX),
            KeyEvent::Ctrl('d') => {
                let step = (self.layout.viewport_height * 0.5).max(KEY_SCROLL_STEP_PX);
                self.scroll_by(step)
            }
            KeyEvent::Ctrl('u') => {
                let step = (self.layout.viewport_height * 0.5).max(KEY_SCROLL_STEP_PX);
                self.scroll_by(-step)
            }
            KeyEvent::PageDown => {
                let step = (self.layout.viewport_height * 0.8).max(KEY_SCROLL_STEP_PX);
                self.scroll_by(step)
            }
            KeyEvent::PageUp => {
                let step = (self.layout.viewport_height * 0.8).max(KEY_SCROLL_STEP_PX);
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
        if self
            .last_scroll_at
            .is_some_and(|t| t.elapsed() < SCROLL_HOVER_QUIET_WINDOW)
        {
            return ControllerAction::None;
        }
        let prev_time = self.hovered_time_ns;
        let prev_tip = self.hovered_tooltip.clone();
        self.hovered_panel = Some(panel_idx);
        if body_y >= 0.0
            && let Some(cached) = self.cache.latest_for_panel(panel_idx)
        {
            let lx = (local_x - 1.0).max(0.0);
            self.hovered_tooltip = hit_at(&cached.scene, lx, body_y)
                .and_then(|h| h.title.as_deref().map(str::to_owned));
            // Quantize horizontal hairline position to 4 logical px steps so
            // 1 px pointer micro-jitter doesn't flood full-frame redraws.
            let snapped_lx = (lx / 4.0).round() * 4.0;
            self.hovered_time_ns = cached.scene.time_axis.and_then(|axis| {
                if axis.to_ns > axis.from_ns && cached.scene.width > 0.0 {
                    let frac = (snapped_lx / cached.scene.width).clamp(0.0, 1.0);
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
            MouseKind::WheelUp => return self.scroll_by(-WHEEL_SCROLL_STEP_PX),
            MouseKind::WheelDown => return self.scroll_by(WHEEL_SCROLL_STEP_PX),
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
        self.panel_worker = Some(PanelRasterWorker::spawn(
            self.compiled.clone(),
            Arc::clone(&wake),
        ));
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
            && !embedded.stop_child.swap(true, Ordering::SeqCst)
        {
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
        let rasters_changed = self.drain_panel_rasters();
        let changed = watcher_changed || queries_changed || rasters_changed;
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

        let ready_count = self
            .panels
            .iter()
            .filter(|p| matches!(p.state, PanelLoadState::Ready { .. }))
            .count();
        format_board_status_lines(&BoardStatusContext {
            title: &self.base_spec.title,
            lifecycle: &self.watcher_state.lifecycle,
            layout: &self.layout,
            scroll_y: self.scroll_y,
            window_label: self.window_label(),
            ready_count,
            total_count: self.panels.len(),
            focus_summary: self.focus.summary(),
            compare_prev: self.flags.compare_prev,
            refresh_paused: self.flags.refresh_paused,
            search_mode: self.flags.search_mode,
            search_query: &self.search_query,
            hovered_tooltip: self.hovered_tooltip.as_deref(),
            notice: self.notice.as_deref(),
            embedded_run: self.embedded_run.is_some(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry_cli::dashboard::load_service_health_dashboard;

    #[test]
    fn cadence_refresh_scroll_steps_and_fingerprint_dedup() {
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

        // Wheel scroll step is finer than keyboard step, and scrolling clears hover
        // and suppresses immediate hover hairline thrash.
        const { assert!(WHEEL_SCROLL_STEP_PX < KEY_SCROLL_STEP_PX) };
        let spec = load_service_health_dashboard().expect("service-health");
        let mut ctrl = DashboardController::new(DashboardControllerOptions {
            spec,
            explicit_source: true,
            source_mode: RunSourceMode::FollowLatest {
                runs_dir: PathBuf::from("/nonexistent-microscope-scroll-test"),
            },
            service: None,
            fixed_window: None,
            initial_preset_idx: 3,
            refresh_policy: RefreshPolicy::Off,
            scale_override: Some(1),
            embedded_run: None,
        })
        .expect("controller");
        ctrl.ensure_layout(960.0, 420.0);
        assert!(ctrl.layout.max_scroll_y > 100.0);
        ctrl.hovered_time_ns = Some(42);
        let act = ctrl.handle_board_mouse(
            MouseEvent {
                kind: MouseKind::WheelDown,
                x: 100,
                y: 100,
                modifiers: 0,
            },
            Some((100.0, 100.0)),
        );
        assert_eq!(act, ControllerAction::RedrawFrame);
        assert!((ctrl.scroll_y - WHEEL_SCROLL_STEP_PX).abs() < 0.01);
        assert_eq!(ctrl.hovered_time_ns, None);
        // Immediate mouse move during active scroll must not fight scroll with redraws.
        let hover_during_scroll = ctrl.handle_board_mouse(
            MouseEvent {
                kind: MouseKind::Move(0),
                x: 120,
                y: 120,
                modifiers: 0,
            },
            Some((120.0, 120.0)),
        );
        assert_eq!(hover_during_scroll, ControllerAction::None);

        // Content fingerprint stays identical for equal SQL payloads and changes on mutation.
        let q1 = PanelData::Sql(crate::telemetry_cli::ExecutedQuery {
            engine: "duckdb".to_owned(),
            table: "spans".to_owned(),
            window: None,
            columns: vec![crate::telemetry_cli::uds_server::ColumnJson {
                name: "value".to_owned(),
                ty: "f64".to_owned(),
            }],
            rows: vec![vec![serde_json::json!(12.5)]],
            truncated: false,
        });
        let q2 = q1.clone();
        let q3 = PanelData::Sql(crate::telemetry_cli::ExecutedQuery {
            engine: "duckdb".to_owned(),
            table: "spans".to_owned(),
            window: None,
            columns: vec![crate::telemetry_cli::uds_server::ColumnJson {
                name: "value".to_owned(),
                ty: "f64".to_owned(),
            }],
            rows: vec![vec![serde_json::json!(13.0)]],
            truncated: false,
        });
        assert_eq!(q1.content_fingerprint(), q2.content_fingerprint());
        assert_ne!(q1.content_fingerprint(), q3.content_fingerprint());
    }
}
