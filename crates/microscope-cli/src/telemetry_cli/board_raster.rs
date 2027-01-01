//! Background per-panel WASM projection and CPU rasterizer worker.
//!
//! Keeps [`super::board::DashboardController`] completely non-blocking during
//! scrolling and periodic live refreshes: visible cache misses are prioritized
//! at the front of the queue while off-screen ready panels are pre-warmed behind
//! them so scrolling down hits warm cached pixmaps immediately.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::JoinHandle;

use microscope_visual::project::{DataResult, Projection};
use microscope_visual::selection::TimeIntervalNs;
use microscope_visual::{
    CompiledVisualModule, HostValue, RasterImage, RasterOptions, RasterSession, ResolvedScene,
    ThemeMode,
};

use crate::sys::WakeWriter;

use super::board_chrome::{PanelCacheKey, PanelSlot};
use super::board_focus::{BoardFocus, narrow_executed_query};
use super::board_layout::CardRect;
use super::board_query::PanelData;
use super::cross_signal::{
    DEFAULT_LIVE_TAIL_CAPACITY, LiveTailBuffer, executed_query_to_rows, logs_from_query,
    logs_to_rows, spans_from_query, spans_to_waterfall_rows,
};
use super::visual::{TelemetryView, build_projection_scene};

/// Builds a zoomed full-pane [`TelemetryView`] from a ready dashboard [`PanelSlot`].
pub(crate) fn build_expanded_view(
    slot: &PanelSlot,
    data: &PanelData,
    proj: Projection,
    focus: &BoardFocus,
    interval: Option<TimeIntervalNs>,
) -> Option<TelemetryView> {
    match data {
        PanelData::Profile(correlated) => Some(TelemetryView::Profile {
            projection: proj,
            correlated: correlated.clone(),
            selected: 0,
        }),
        PanelData::Sql(executed) => {
            let narrowed = narrow_executed_query(executed, focus);
            Some(match proj {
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
            })
        }
        PanelData::Empty => None,
    }
}

/// Computes logical body dimensions and backing pixel dimensions `(body_w, body_h, w_px, h_px)`
/// for a dashboard card at `scale_x10`.
pub(crate) fn card_body_backing_size(card: &CardRect, scale_x10: u16) -> (f64, f64, u32, u32) {
    let scale = f64::from(scale_x10) / 10.0;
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
    (body_w, body_h, w_px, h_px)
}

/// Input specification for one asynchronous panel rasterization job.
pub(crate) struct PanelRasterJob {
    pub cache_key: PanelCacheKey,
    pub projection: Projection,
    pub fields: BTreeMap<String, String>,
    pub options: BTreeMap<String, HostValue>,
    pub data: PanelData,
    pub focus: BoardFocus,
    pub interval: Option<TimeIntervalNs>,
    pub body_w: f64,
    pub body_h: f64,
    pub theme: ThemeMode,
    pub high_priority: bool,
}

/// Completed panel pixmap and hit-test scene returned from [`PanelRasterWorker`].
pub(crate) struct PanelRasterResult {
    pub cache_key: PanelCacheKey,
    pub image: Arc<RasterImage>,
    pub scene: ResolvedScene,
    pub indices: Vec<usize>,
}

struct QueueState {
    queue: VecDeque<PanelRasterJob>,
    shutdown: bool,
}

/// Single-threaded background WASM + `tiny-skia` panel rasterizer with
/// visible-first priority queueing, per-panel replacement, and key deduplication.
pub(crate) struct PanelRasterWorker {
    shared: Arc<(Mutex<QueueState>, Condvar)>,
    in_flight: BTreeSet<PanelCacheKey>,
    rx: mpsc::Receiver<PanelRasterResult>,
    handle: Option<JoinHandle<()>>,
}

impl PanelRasterWorker {
    pub(crate) fn spawn(compiled: CompiledVisualModule, wake: Arc<WakeWriter>) -> Self {
        let shared = Arc::new((
            Mutex::new(QueueState {
                queue: VecDeque::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let (tx, rx) = mpsc::channel::<PanelRasterResult>();
        let shared_c = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("microscope-board-raster".to_owned())
            .spawn(move || {
                worker_loop(&shared_c, &compiled, &tx, &wake);
            })
            .ok();

        Self {
            shared,
            in_flight: BTreeSet::new(),
            rx,
            handle,
        }
    }

    /// Enqueues `job` unless its exact [`PanelCacheKey`] is already queued or
    /// currently rendering. Replaces any older unstarted job for the same
    /// `panel_idx` so rapid data/resize updates never waste work.
    pub(crate) fn submit(&mut self, job: PanelRasterJob) {
        if self.in_flight.contains(&job.cache_key) {
            // If a previously low-priority queued job is now visible, promote it.
            if job.high_priority {
                let (lock, _) = &*self.shared;
                let mut guard = lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(pos) = guard
                    .queue
                    .iter()
                    .position(|q| q.cache_key == job.cache_key && !q.high_priority)
                    && let Some(mut promoted) = guard.queue.remove(pos)
                {
                    promoted.high_priority = true;
                    guard.queue.push_front(promoted);
                }
            }
            return;
        }

        let key = job.cache_key;
        self.in_flight.insert(key);
        let (lock, cvar) = &*self.shared;
        {
            let mut guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Drop any superseded queued job for the same panel slot.
            guard.queue.retain(|old| {
                let drop_old = old.cache_key.panel_idx == key.panel_idx;
                if drop_old {
                    self.in_flight.remove(&old.cache_key);
                }
                !drop_old
            });
            if job.high_priority {
                guard.queue.push_front(job);
            } else {
                guard.queue.push_back(job);
            }
            drop(guard);
            cvar.notify_one();
        }
    }

    /// Clears all pending queued jobs (e.g., on dashboard hot-swap).
    pub(crate) fn clear_pending(&mut self) {
        let (lock, _) = &*self.shared;
        let mut guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for old in guard.queue.drain(..) {
            self.in_flight.remove(&old.cache_key);
        }
    }

    /// Drains all completed panel raster results without blocking.
    pub(crate) fn drain_results(&mut self) -> Vec<PanelRasterResult> {
        let mut out = Vec::new();
        while let Ok(res) = self.rx.try_recv() {
            self.in_flight.remove(&res.cache_key);
            out.push(res);
        }
        out
    }
}

impl Drop for PanelRasterWorker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.shared;
        {
            let mut guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.shutdown = true;
            guard.queue.clear();
            drop(guard);
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Synchronously runs projection + WASM + CPU rasterization for one panel job.
pub(crate) fn rasterize_panel_job(
    compiled: &CompiledVisualModule,
    session: &mut RasterSession,
    job: &PanelRasterJob,
) -> Option<PanelRasterResult> {
    let data_res = match &job.data {
        PanelData::Profile(correlated) => DataResult::Tree(correlated.tree.clone()),
        PanelData::Sql(executed) => {
            let narrowed = narrow_executed_query(executed, &job.focus);
            let rows = match job.projection {
                Projection::Waterfall => spans_to_waterfall_rows(
                    &spans_from_query(&narrowed, job.interval),
                    job.interval,
                ),
                Projection::Logs => {
                    logs_to_rows(&logs_from_query(&narrowed, job.interval), job.interval)
                }
                _ => executed_query_to_rows(&narrowed),
            };
            DataResult::Rows(rows)
        }
        PanelData::Empty => return None,
    };

    let (scene, indices, _) = build_projection_scene(
        compiled,
        job.projection,
        &job.fields,
        &data_res,
        job.body_w,
        0.0,
        job.body_h,
        &job.options,
        job.theme,
    )
    .ok()
    .flatten()?;

    let img = session
        .rasterize_scene(
            &scene,
            RasterOptions {
                scale: f32::from(job.cache_key.scale_x10) / 10.0,
                ..RasterOptions::default()
            },
        )
        .ok()?;

    Some(PanelRasterResult {
        cache_key: job.cache_key,
        image: Arc::new(img),
        scene,
        indices,
    })
}

fn worker_loop(
    shared: &(Mutex<QueueState>, Condvar),
    compiled: &CompiledVisualModule,
    tx: &mpsc::Sender<PanelRasterResult>,
    wake: &WakeWriter,
) {
    let mut session = RasterSession::new();
    let (lock, cvar) = shared;
    loop {
        let job = {
            let mut guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if guard.shutdown {
                    return;
                }
                if let Some(j) = guard.queue.pop_front() {
                    break j;
                }
                guard = cvar
                    .wait(guard)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };

        if let Some(result) = rasterize_panel_job(compiled, &mut session, &job)
            && tx.send(result).is_ok()
        {
            wake.wake();
        }
    }
}
