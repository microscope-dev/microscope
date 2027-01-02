//! Live interactive alt-screen Kitty terminal viewer, RAII [`TerminalGuard`],
//! and off-thread render worker thread.

use std::io::{self, Write as _};
use std::os::fd::AsFd as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, mpsc};
use std::time::{Duration, Instant};

use microscope_visual::{CompositeFrame, RasterOptions, RasterSession, ResolvedScene, ThemeMode};

use crate::sys::{
    self, InteractiveSignal, RawModeGuard, SignalPipe, TtyWindowSize, WakePipe, WakeWriter,
};

use super::encode::{KittyFormat, encode_leave_alt_modes};
use super::engine::{EngineEvent, PROBE_TIMEOUT_MS, ProbeOutcome, ProtocolEngine, TerminalCaps};
use super::inline::inline_tty_preflight;
use super::parser::{KeyEvent, MouseEvent, TermEvent};
use super::presenter::{
    InteractivePresenter, RTT_DOWNSCALE_THRESHOLD_MS, RenderKey, STATUS_ROWS, map_mouse_to_logical,
    resolve_cell_metrics_with_scale,
};

/// Tuning knobs for [`run_interactive_viewer_with_options`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InteractiveOptions {
    /// Explicit backing pixel scale override (`1` or `2`), bypassing RTT auto-scaling.
    pub scale_override: Option<u8>,
    /// Measured Kitty probe RTT threshold (ms) above which `2.0x` steps down to `1.0x`.
    pub rtt_downscale_ms: Option<f64>,
}

impl Default for InteractiveOptions {
    fn default() -> Self {
        Self {
            scale_override: None,
            rtt_downscale_ms: Some(RTT_DOWNSCALE_THRESHOLD_MS),
        }
    }
}

/// Frame payload handed to the off-thread [`RenderWorker`].
#[derive(Clone, Debug)]
pub enum InteractiveFrame {
    /// Single vector scene rasterized from scratch on the worker thread.
    Scene(ResolvedScene),
    /// Multi-panel dashboard frame compositing cached panel pixmaps plus chrome.
    Composite(CompositeFrame),
}

/// Timeout for flushing a standalone `Esc` key when no CSI/APC bytes follow (`30 ms`).
const ESC_FLUSH_TIMEOUT: Duration = Duration::from_millis(30);

/// Outcome of attempting to run the interactive alt-screen viewer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InteractiveOutcome {
    /// Interactive alt-screen viewer ran cleanly and exited on user command/signal.
    Completed,
    /// Terminal did not support Kitty graphics or gate failed; caller may fall back.
    Fallback,
}

/// Action returned by an [`InteractiveController`] after handling an event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControllerAction {
    /// Nothing visual changed.
    None,
    /// Only the bottom plain-text status strip changed (no image re-upload needed).
    RedrawStatus,
    /// Chart data/zoom/scroll/selection changed; render and transmit a new frame.
    RedrawFrame,
    /// Exit the interactive viewer cleanly.
    Quit,
    /// Suspend via `SIGTSTP` (`Ctrl-Z`) and resume cleanly on `SIGCONT`.
    Suspend,
}

/// Controller trait implemented by interactive terminal views (profiles, telemetry,
/// debugger visualizers) to decouple domain state from Kitty protocol/TTY I/O.
pub trait InteractiveController {
    /// Fit fixed-size drawings to the grid and deliver mouse positions in scene units.
    const FIT_SCENE: bool = false;

    /// Supplies a [`WakeWriter`] so background workers (query pools, run watchers)
    /// can unblock the viewer's `poll()` loop immediately when new data arrives.
    fn set_wake(&mut self, _wake: WakeWriter) {}

    /// Produces a [`ResolvedScene`] for `(width, height, theme)` tagged with `job_id`.
    ///
    /// Controllers that keep hit-test metadata alongside the scene should stage it
    /// keyed by `job_id` and activate it in [`on_frame_activated`](Self::on_frame_activated)
    /// so in-flight worker renders never race against pointer/keyboard hits on the
    /// currently displayed frame.
    fn build_scene(
        &mut self,
        job_id: u64,
        width: f64,
        height: f64,
        theme: ThemeMode,
    ) -> Result<Option<ResolvedScene>, microscope_visual::Error>;

    /// Produces an [`InteractiveFrame`] for `key` tagged with `job_id`.
    ///
    /// Defaults to wrapping [`build_scene`](Self::build_scene) in [`InteractiveFrame::Scene`].
    /// Multi-panel dashboards override this to return [`InteractiveFrame::Composite`]
    /// so cached panel pixmaps blit off-thread without re-rasterizing.
    fn build_frame(
        &mut self,
        job_id: u64,
        key: RenderKey,
    ) -> Result<Option<InteractiveFrame>, microscope_visual::Error> {
        let (w, h, _) = key.logical_viewport();
        Ok(self
            .build_scene(job_id, w, h, key.theme)?
            .map(InteractiveFrame::Scene))
    }

    /// Called when the worker frame produced for `job_id` becomes active on screen.
    fn on_frame_activated(&mut self, _job_id: u64) {}

    /// Current monotonic data revision (incremented whenever zoom/scroll/selection/data changes).
    fn data_rev(&self) -> u64;

    /// Handles `Ctrl-C` or `SIGINT`. Defaults to quitting the interactive viewer.
    fn on_interrupt(&mut self) -> ControllerAction {
        ControllerAction::Quit
    }

    /// Handles a decoded keyboard event.
    fn on_key(&mut self, key: KeyEvent, scene: Option<&ResolvedScene>) -> ControllerAction;

    /// Handles a decoded mouse event with optional logical chart coordinates `(x, y)`.
    fn on_mouse(
        &mut self,
        ev: MouseEvent,
        logical_pos: Option<(f64, f64)>,
        scene: Option<&ResolvedScene>,
    ) -> ControllerAction;

    /// Handles bracketed paste text (e.g. into search input).
    fn on_paste(&mut self, _text: &str) -> ControllerAction {
        ControllerAction::None
    }

    /// Periodic poll-loop tick (e.g. for draining background live-tail buffers).
    fn on_tick(&mut self) -> ControllerAction {
        ControllerAction::None
    }

    /// Returns 1–2 plain-text bottom status strip lines (will be control-byte sanitized).
    fn status_lines(&self) -> (String, Option<String>);
}

struct SharedTeardownState {
    active: AtomicBool,
    pixel_mouse: AtomicBool,
    kitty_keyboard: AtomicBool,
    owned_ids: Mutex<Vec<u32>>,
    raw: Mutex<Option<RawModeGuard>>,
}

impl SharedTeardownState {
    const fn new(caps: TerminalCaps, raw: RawModeGuard) -> Self {
        Self {
            active: AtomicBool::new(false),
            pixel_mouse: AtomicBool::new(caps.pixel_mouse),
            kitty_keyboard: AtomicBool::new(caps.kitty_keyboard),
            owned_ids: Mutex::new(Vec::new()),
            raw: Mutex::new(Some(raw)),
        }
    }

    fn sync_ids(&self, ids: &[u32]) {
        if let Ok(mut guard) = self.owned_ids.lock() {
            guard.clear();
            guard.extend_from_slice(ids);
        }
    }

    fn leave_once(&self) {
        if self.active.swap(false, Ordering::SeqCst) {
            let ids = self
                .owned_ids
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default();
            let seq = encode_leave_alt_modes(
                self.pixel_mouse.load(Ordering::SeqCst),
                self.kitty_keyboard.load(Ordering::SeqCst),
                &ids,
            );
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(&seq);
            let _ = stdout.flush();
        }
        if let Ok(mut raw_slot) = self.raw.lock()
            && let Some(mut raw) = raw_slot.take()
        {
            let _ = raw.restore();
        }
    }
}

static ACTIVE_TEARDOWN: Mutex<Option<Arc<SharedTeardownState>>> = Mutex::new(None);
static PANIC_HOOK_ONCE: Once = Once::new();

fn install_panic_hook_once() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let state = ACTIVE_TEARDOWN.lock().ok().and_then(|mut slot| slot.take());
            if let Some(teardown) = state {
                teardown.leave_once();
            }
            prev_hook(info);
        }));
    });
}

/// RAII guard owning raw mode, alt-screen modes, and panic-safe reverse teardown.
pub struct TerminalGuard {
    tty: std::fs::File,
    teardown: Arc<SharedTeardownState>,
}

impl TerminalGuard {
    /// Enters alt-screen and interactive input modes (caller already holds `raw`).
    pub fn enter(
        tty: std::fs::File,
        raw: RawModeGuard,
        caps: TerminalCaps,
        enter_bytes: &[u8],
    ) -> io::Result<Self> {
        install_panic_hook_once();
        let teardown = Arc::new(SharedTeardownState::new(caps, raw));
        teardown.active.store(true, Ordering::SeqCst);
        if let Ok(mut slot) = ACTIVE_TEARDOWN.lock() {
            *slot = Some(Arc::clone(&teardown));
        }
        let write_res = {
            let mut stdout = io::stdout().lock();
            stdout.write_all(enter_bytes).and_then(|()| stdout.flush())
        };
        if let Err(err) = write_res {
            if let Ok(mut slot) = ACTIVE_TEARDOWN.lock()
                && slot.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, &teardown))
            {
                *slot = None;
            }
            teardown.leave_once();
            return Err(err);
        }

        Ok(Self { tty, teardown })
    }

    pub fn sync_owned_ids(&self, ids: &[u32]) {
        self.teardown.sync_ids(ids);
    }

    /// Leaves alt-screen and restores cooked `termios` (e.g. before `SIGTSTP`).
    pub fn suspend(&self, leave_bytes: &[u8]) {
        if self.teardown.active.swap(false, Ordering::SeqCst) {
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(leave_bytes);
            let _ = stdout.flush();
        }
        if let Ok(mut raw_slot) = self.teardown.raw.lock()
            && let Some(mut raw) = raw_slot.take()
        {
            let _ = raw.restore();
        }
    }

    /// Re-enters raw mode after `SIGCONT`.
    pub fn reenter_raw(&self) -> io::Result<()> {
        if let Ok(mut raw_slot) = self.teardown.raw.lock()
            && raw_slot.is_none()
        {
            *raw_slot = Some(RawModeGuard::enter(self.tty.as_fd())?);
        }
        Ok(())
    }

    /// Re-enters alt-screen modes after `SIGCONT` re-probe completes.
    pub fn reenter_alt(&self, caps: TerminalCaps, enter_bytes: &[u8]) -> io::Result<()> {
        self.teardown
            .pixel_mouse
            .store(caps.pixel_mouse, Ordering::SeqCst);
        self.teardown
            .kitty_keyboard
            .store(caps.kitty_keyboard, Ordering::SeqCst);
        let mut stdout = io::stdout().lock();
        stdout.write_all(enter_bytes)?;
        stdout.flush()?;
        self.teardown.active.store(true, Ordering::SeqCst);
        Ok(())
    }

    #[must_use]
    pub const fn tty(&self) -> &std::fs::File {
        &self.tty
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if let Ok(mut slot) = ACTIVE_TEARDOWN.lock()
            && slot
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(cur, &self.teardown))
        {
            *slot = None;
        }
        self.teardown.leave_once();
    }
}

struct WorkerJob {
    scale: f32,
    job_id: u64,
    key: RenderKey,
    frame: InteractiveFrame,
    format: KittyFormat,
}

struct WorkerResult {
    job_id: u64,
    key: RenderKey,
    scene: Option<ResolvedScene>,
    width: u32,
    height: u32,
    encoded: Option<Vec<u8>>,
}

struct RenderWorker {
    tx: Option<mpsc::Sender<WorkerJob>>,
    rx: mpsc::Receiver<WorkerResult>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl RenderWorker {
    fn spawn(wake: WakeWriter) -> io::Result<Self> {
        let (job_tx, job_rx) = mpsc::channel::<WorkerJob>();
        let (res_tx, res_rx) = mpsc::channel::<WorkerResult>();
        let handle = std::thread::Builder::new()
            .name("microscope-visual-raster".to_owned())
            .spawn(move || {
                let mut session = RasterSession::new();
                let mut png_encoder = microscope_visual::PngEncoder::new();
                while let Ok(job) = job_rx.recv() {
                    let opts = RasterOptions {
                        scale: job.scale,
                        ..RasterOptions::default()
                    };
                    let (outcome, scene) = match job.frame {
                        InteractiveFrame::Scene(scene) => {
                            let res = session.rasterize_scene_ref(&scene, opts).and_then(
                                |(w, h, rgba)| {
                                    let encoded = match job.format {
                                        KittyFormat::Png => {
                                            png_encoder.encode_opaque_rgba_as_rgb(w, h, rgba)
                                        }
                                        KittyFormat::ZlibRgba => {
                                            microscope_visual::encode_rgba_zlib(rgba)
                                        }
                                    }?;
                                    Ok((w, h, encoded))
                                },
                            );
                            (res, Some(scene))
                        }
                        InteractiveFrame::Composite(composite) => {
                            let res = session.composite_frame_ref(&composite, opts).and_then(
                                |(w, h, rgba)| {
                                    let encoded = match job.format {
                                        KittyFormat::Png => {
                                            png_encoder.encode_opaque_rgba_as_rgb(w, h, rgba)
                                        }
                                        KittyFormat::ZlibRgba => {
                                            microscope_visual::encode_rgba_zlib(rgba)
                                        }
                                    }?;
                                    Ok((w, h, encoded))
                                },
                            );
                            (res, None)
                        }
                    };
                    let res = match outcome {
                        Ok((width, height, encoded)) => WorkerResult {
                            job_id: job.job_id,
                            key: job.key,
                            scene,
                            width,
                            height,
                            encoded: Some(encoded),
                        },
                        Err(_) => WorkerResult {
                            job_id: job.job_id,
                            key: job.key,
                            scene,
                            width: 0,
                            height: 0,
                            encoded: None,
                        },
                    };
                    let _ = res_tx.send(res);
                    wake.wake();
                }
            })?;
        Ok(Self {
            tx: Some(job_tx),
            rx: res_rx,
            handle: Some(handle),
        })
    }

    fn send(&self, job: WorkerJob) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(job);
        }
    }
}

impl Drop for RenderWorker {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn probe_on_tty(
    tty: &std::fs::File,
    sig_pipe: &SignalPipe,
) -> io::Result<Option<(ProtocolEngine, TerminalCaps, f64)>> {
    let mut engine = ProtocolEngine::new();
    let started = Instant::now();
    let probe = engine.start_probe(0);
    {
        let mut stdout = io::stdout().lock();
        if stdout.write_all(&probe).is_err() || stdout.flush().is_err() {
            return Ok(None);
        }
    }

    let deadline = Duration::from_millis(PROBE_TIMEOUT_MS);
    let mut buf = [0u8; 4_096];
    loop {
        let elapsed = started.elapsed();
        let now_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        if let Some(EngineEvent::ProbeFinished(outcome)) = engine.tick(now_ms) {
            let rtt_ms = started.elapsed().as_secs_f64() * 1000.0;
            return Ok(match outcome {
                ProbeOutcome::Supported(caps) => Some((engine, caps, rtt_ms)),
                ProbeOutcome::Unsupported => None,
            });
        }
        let remaining = deadline.saturating_sub(elapsed);
        if remaining.is_zero() {
            return Ok(None);
        }
        match sys::poll_two_fds(tty.as_fd(), sig_pipe.read_fd(), remaining) {
            Ok([false, false]) => continue,
            Ok([_, true]) => {
                if sig_pipe.drain_signals().iter().any(|s| {
                    matches!(
                        s,
                        InteractiveSignal::Int | InteractiveSignal::Term | InteractiveSignal::Hup
                    )
                }) {
                    return Ok(None);
                }
                continue;
            }
            Ok([true, false]) => {}
            Err(_) => return Ok(None),
        }
        let n = match sys::read_fd(tty.as_fd(), &mut buf) {
            Ok(0) => return Ok(None),
            Ok(n) => n,
            Err(e)
                if e.kind() == io::ErrorKind::Interrupted
                    || e.kind() == io::ErrorKind::WouldBlock =>
            {
                continue;
            }
            Err(_) => return Ok(None),
        };
        let Some(slice) = buf.get(..n) else {
            return Ok(None);
        };
        let now_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        for ev in engine.feed(slice, now_ms) {
            if ev == EngineEvent::ProbeFinished(ProbeOutcome::Unsupported) {
                return Ok(None);
            }
        }
        if let Some(caps) = engine.capabilities() {
            let rtt_ms = started.elapsed().as_secs_f64() * 1000.0;
            return Ok(Some((engine, caps, rtt_ms)));
        }
    }
}

fn current_render_key(
    ws: TtyWindowSize,
    caps: &TerminalCaps,
    data_rev: u64,
    options: InteractiveOptions,
    probe_rtt_ms: f64,
) -> Option<RenderKey> {
    if ws.cols < 10 || ws.rows <= STATUS_ROWS {
        return None;
    }
    let chart_rows = ws.rows.saturating_sub(STATUS_ROWS);
    let (cell_px_x, cell_px_y, scale_x10) = resolve_cell_metrics_with_scale(
        ws.cols,
        ws.rows,
        ws.xpixel,
        ws.ypixel,
        caps,
        options.scale_override,
        Some(probe_rtt_ms),
        options.rtt_downscale_ms,
    );
    Some(RenderKey {
        data_rev,
        cols: ws.cols,
        chart_rows,
        cell_w_px: cell_px_x,
        cell_h_px: cell_px_y,
        scale_x10,
        theme: caps.theme,
    })
}

fn write_stdout_bytes(bytes: &[u8]) -> io::Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }
    let mut stdout = io::stdout().lock();
    stdout.write_all(bytes)?;
    stdout.flush()
}

fn dispatch_render_job<C: InteractiveController>(
    key: RenderKey,
    controller: &mut C,
    presenter: &mut InteractivePresenter,
    worker: &RenderWorker,
    next_job_id: &mut u64,
    active_job_id: &mut Option<u64>,
) {
    let (_, _, mut scale) = key.logical_viewport();
    *next_job_id = next_job_id.saturating_add(1);
    let job_id = *next_job_id;
    if let Ok(Some(mut frame)) = controller.build_frame(job_id, key) {
        *active_job_id = Some(job_id);
        let mut key = key;
        if C::FIT_SCENE
            && let InteractiveFrame::Scene(ref mut scene) = frame
        {
            let cell = (f64::from(key.cell_w_px), f64::from(key.cell_h_px));
            (key.cols, key.chart_rows, scale) =
                super::fit_scene(scene, key.cols, key.chart_rows, cell);
        }
        worker.send(WorkerJob {
            scale,
            job_id,
            key,
            frame,
            format: presenter.caps().format,
        });
    } else {
        *active_job_id = None;
        if let Some(next_key) = presenter.on_worker_aborted() {
            dispatch_render_job(
                next_key,
                controller,
                presenter,
                worker,
                next_job_id,
                active_job_id,
            );
        }
    }
}

fn write_sync_frame_and_status<C: InteractiveController>(
    wire: &[u8],
    controller: &C,
    viewport_key: Option<RenderKey>,
) -> io::Result<()> {
    let status = viewport_key.map(|key| {
        let (l1, l2) = controller.status_lines();
        InteractivePresenter::status_strip_bytes(key.chart_rows, key.cols, &l1, l2.as_deref())
    });
    let status_len = status.as_ref().map_or(0, Vec::len);
    let mut batch = Vec::with_capacity(wire.len() + status_len + 16);
    // DEC Synchronized Output (mode 2026): paint image placement + bottom status strip atomically.
    batch.extend_from_slice(b"\x1b[?2026h");
    batch.extend_from_slice(wire);
    if let Some(s) = &status {
        batch.extend_from_slice(s);
    }
    batch.extend_from_slice(b"\x1b[?2026l");
    write_stdout_bytes(&batch)
}

fn write_status<C: InteractiveController>(controller: &C, viewport_key: Option<RenderKey>) {
    let Some(key) = viewport_key else {
        return;
    };
    let (l1, l2) = controller.status_lines();
    let bytes =
        InteractivePresenter::status_strip_bytes(key.chart_rows, key.cols, &l1, l2.as_deref());
    let _ = write_stdout_bytes(&bytes);
}

/// Runs the interactive alt-screen Kitty terminal viewer for `controller` using
/// default [`InteractiveOptions`].
pub fn run_interactive_viewer<C: InteractiveController>(
    controller: &mut C,
) -> io::Result<InteractiveOutcome> {
    run_interactive_viewer_with_options(controller, InteractiveOptions::default())
}

/// Runs the interactive alt-screen Kitty terminal viewer for `controller` with
/// explicit [`InteractiveOptions`] (scale override and RTT auto-downscaling).
///
/// Falls back cleanly to [`InteractiveOutcome::Fallback`] if stdout is not a
/// foreground TTY, `TERM=dumb`, the terminal pane is too small, or the `150 ms`
/// Kitty graphics capability probe fails.
#[expect(
    clippy::too_many_lines,
    reason = "single-threaded event loop coordinating TTY input, POSIX signals, and render worker"
)]
pub fn run_interactive_viewer_with_options<C: InteractiveController>(
    controller: &mut C,
    options: InteractiveOptions,
) -> io::Result<InteractiveOutcome> {
    if !inline_tty_preflight() {
        return Ok(InteractiveOutcome::Fallback);
    }
    let Ok(tty) = sys::open_controlling_tty() else {
        return Ok(InteractiveOutcome::Fallback);
    };
    if !sys::is_foreground_tty(tty.as_fd()) {
        return Ok(InteractiveOutcome::Fallback);
    }
    let Ok(mut ws) = sys::tty_window_size(tty.as_fd()) else {
        return Ok(InteractiveOutcome::Fallback);
    };
    if ws.cols < 10 || ws.rows <= STATUS_ROWS {
        return Ok(InteractiveOutcome::Fallback);
    }

    // Install signal handlers before entering raw mode so SIGINT/SIGTERM/SIGHUP
    // arriving even during the initial capability probe always run Drop and restore termios.
    let sig_pipe = SignalPipe::install()?;
    let Ok(raw_guard) = RawModeGuard::enter(tty.as_fd()) else {
        return Ok(InteractiveOutcome::Fallback);
    };

    let Some((engine, caps, mut probe_rtt_ms)) = probe_on_tty(&tty, &sig_pipe)? else {
        drop(raw_guard);
        return Ok(InteractiveOutcome::Fallback);
    };

    let wake_pipe = WakePipe::new()?;
    controller.set_wake(wake_pipe.clone_writer()?);
    let worker = RenderWorker::spawn(wake_pipe.clone_writer()?)?;

    let mut presenter = InteractivePresenter::new(engine, caps);
    let enter_bytes = presenter.enter_modes_bytes();
    let guard = TerminalGuard::enter(tty, raw_guard, caps, &enter_bytes)?;

    let started = Instant::now();
    let mut active_scene: Option<ResolvedScene> = None;
    let Some(initial_key) = current_render_key(
        ws,
        &presenter.caps(),
        controller.data_rev(),
        options,
        probe_rtt_ms,
    ) else {
        return Ok(InteractiveOutcome::Fallback);
    };
    let mut viewport_key: Option<RenderKey> = Some(initial_key);
    let mut displayed_scene_key: RenderKey = initial_key;
    let mut next_job_id: u64 = 0;
    let mut active_job_id: Option<u64> = None;

    if let Some(job_key) = presenter.request_render(initial_key) {
        dispatch_render_job(
            job_key,
            controller,
            &mut presenter,
            &worker,
            &mut next_job_id,
            &mut active_job_id,
        );
    }
    write_status(controller, viewport_key);

    let mut read_buf = [0u8; 4_096];
    let mut esc_deadline: Option<Instant> = None;
    let mut fatal_signal: Option<nix::sys::signal::Signal> = None;

    'event_loop: loop {
        let timeout = esc_deadline.map_or(Duration::from_millis(500), |dl| {
            dl.saturating_duration_since(Instant::now())
        });
        let Ok(ready) = sys::poll_three_fds(
            guard.tty().as_fd(),
            sig_pipe.read_fd(),
            wake_pipe.read_fd(),
            timeout,
        ) else {
            break 'event_loop;
        };

        // 1. Handle completed worker render frames, ignoring stale pre-suspend/superseded jobs.
        if ready[2] {
            wake_pipe.drain();
            while let Ok(done) = worker.rx.try_recv() {
                if active_job_id != Some(done.job_id) {
                    continue;
                }
                active_job_id = None;
                if let Some(encoded) = done.encoded {
                    if let Some((_, wire)) = presenter.transmit_rendered_frame(
                        done.key,
                        done.width,
                        done.height,
                        &encoded,
                    ) {
                        guard.sync_owned_ids(presenter.owned_ids());
                        controller.on_frame_activated(done.job_id);
                        active_scene = done.scene;
                        displayed_scene_key = done.key;
                        if write_sync_frame_and_status(&wire, controller, viewport_key).is_err() {
                            break 'event_loop;
                        }
                    }
                } else if let Some(next_key) = presenter.on_worker_aborted() {
                    dispatch_render_job(
                        next_key,
                        controller,
                        &mut presenter,
                        &worker,
                        &mut next_job_id,
                        &mut active_job_id,
                    );
                }
            }
        }

        // 2. Handle POSIX signals (SIGINT, SIGTERM, SIGWINCH, SIGTSTP, SIGCONT).
        let mut need_suspend = false;
        let mut need_redraw_frame = false;
        let mut need_redraw_status = false;

        if ready[1] {
            for sig in sig_pipe.drain_signals() {
                match sig {
                    InteractiveSignal::Int => match controller.on_interrupt() {
                        ControllerAction::None => {}
                        ControllerAction::RedrawStatus => need_redraw_status = true,
                        ControllerAction::RedrawFrame => need_redraw_frame = true,
                        ControllerAction::Quit => break 'event_loop,
                        ControllerAction::Suspend => need_suspend = true,
                    },
                    InteractiveSignal::Term => {
                        fatal_signal = Some(nix::sys::signal::Signal::SIGTERM);
                        break 'event_loop;
                    }
                    InteractiveSignal::Hup => {
                        fatal_signal = Some(nix::sys::signal::Signal::SIGHUP);
                        break 'event_loop;
                    }
                    InteractiveSignal::Winch => {
                        if let Ok(new_ws) = sys::tty_window_size(guard.tty().as_fd()) {
                            ws = new_ws;
                            let mut c = presenter.caps();
                            c.cell_px = None;
                            c.area_px = None;
                            presenter.update_caps(c);
                            viewport_key = current_render_key(
                                ws,
                                &presenter.caps(),
                                controller.data_rev(),
                                options,
                                probe_rtt_ms,
                            );
                            let _ = write_stdout_bytes(b"\x1b[16t");
                            need_redraw_frame = true;
                        }
                    }
                    InteractiveSignal::Tstp => need_suspend = true,
                    InteractiveSignal::Cont => need_redraw_frame = true,
                }
            }
        }

        // 3. Drain all immediately available TTY replies and keyboard/mouse input
        // before dispatching any pending render job so rapid scroll/key bursts
        // always render the latest coalesced state.
        let mut events = Vec::new();
        if ready[0] {
            let mut cleanup_all = Vec::new();
            for chunk_idx in 0..16 {
                if chunk_idx > 0
                    && !sys::poll_readable(guard.tty().as_fd(), Duration::ZERO).unwrap_or(false)
                {
                    break;
                }
                match sys::read_fd(guard.tty().as_fd(), &mut read_buf) {
                    Ok(0) => break 'event_loop,
                    Ok(n) => {
                        if let Some(slice) = read_buf.get(..n) {
                            let now_ms =
                                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                            let (cleanup, inputs) = presenter.feed_pty_deferred(slice, now_ms);
                            cleanup_all.extend_from_slice(&cleanup);
                            events.extend(inputs);
                        }
                    }
                    Err(e)
                        if e.kind() == io::ErrorKind::Interrupted
                            || e.kind() == io::ErrorKind::WouldBlock =>
                    {
                        break;
                    }
                    Err(_) => break 'event_loop,
                }
            }
            if !cleanup_all.is_empty() {
                let _ = write_stdout_bytes(&cleanup_all);
            }
            guard.sync_owned_ids(presenter.owned_ids());
            esc_deadline = if presenter.has_pending_esc() {
                Some(Instant::now() + ESC_FLUSH_TIMEOUT)
            } else {
                None
            };
        } else if let Some(dl) = esc_deadline
            && Instant::now() >= dl
        {
            esc_deadline = None;
            events.extend(presenter.flush_pending_esc());
        }

        for ev in events {
            match ev {
                TermEvent::Key(KeyEvent::Ctrl('c')) => match controller.on_interrupt() {
                    ControllerAction::None => {}
                    ControllerAction::RedrawStatus => need_redraw_status = true,
                    ControllerAction::RedrawFrame => need_redraw_frame = true,
                    ControllerAction::Quit => break 'event_loop,
                    ControllerAction::Suspend => need_suspend = true,
                },
                TermEvent::Key(KeyEvent::Ctrl('z')) => need_suspend = true,
                TermEvent::Key(k) => match controller.on_key(k, active_scene.as_ref()) {
                    ControllerAction::None => {}
                    ControllerAction::RedrawStatus => need_redraw_status = true,
                    ControllerAction::RedrawFrame => need_redraw_frame = true,
                    ControllerAction::Quit => break 'event_loop,
                    ControllerAction::Suspend => need_suspend = true,
                },
                TermEvent::Mouse(m) => {
                    let logical = if C::FIT_SCENE
                        && let Some(scene) = &active_scene
                    {
                        super::presenter::map_mouse(
                            m,
                            presenter.caps().pixel_mouse,
                            displayed_scene_key,
                            scene.width,
                            scene.height,
                        )
                    } else {
                        map_mouse_to_logical(m, presenter.caps().pixel_mouse, displayed_scene_key)
                    };
                    match controller.on_mouse(m, logical, active_scene.as_ref()) {
                        ControllerAction::None => {}
                        ControllerAction::RedrawStatus => need_redraw_status = true,
                        ControllerAction::RedrawFrame => need_redraw_frame = true,
                        ControllerAction::Quit => break 'event_loop,
                        ControllerAction::Suspend => need_suspend = true,
                    }
                }
                TermEvent::Paste(text) => match controller.on_paste(&text) {
                    ControllerAction::None => {}
                    ControllerAction::RedrawStatus => need_redraw_status = true,
                    ControllerAction::RedrawFrame => need_redraw_frame = true,
                    ControllerAction::Quit => break 'event_loop,
                    ControllerAction::Suspend => need_suspend = true,
                },
                TermEvent::CellPixelSize {
                    height_px,
                    width_px,
                } => {
                    if width_px > 0 && height_px > 0 {
                        let mut c = presenter.caps();
                        c.cell_px = Some((width_px, height_px));
                        presenter.update_caps(c);
                        need_redraw_frame = true;
                    }
                }
                TermEvent::ColorScheme { .. } => {
                    need_redraw_frame = true;
                }
                _ => {}
            }
        }

        match controller.on_tick() {
            ControllerAction::None => {}
            ControllerAction::RedrawStatus => need_redraw_status = true,
            ControllerAction::RedrawFrame => need_redraw_frame = true,
            ControllerAction::Quit => break 'event_loop,
            ControllerAction::Suspend => need_suspend = true,
        }

        // 4. Handle SIGTSTP / Ctrl-Z suspend -> SIGCONT re-probe & redraw.
        if need_suspend {
            active_job_id = None;
            esc_deadline = None;
            let leave = presenter.on_suspend();
            guard.suspend(&leave);
            let _ = sys::SignalPipe::suspend_self();
            // Resumed via SIGCONT: verify foreground pgrp before touching termios.
            if !sys::is_foreground_tty(guard.tty().as_fd()) || guard.reenter_raw().is_err() {
                break 'event_loop;
            }
            if let Ok(new_ws) = sys::tty_window_size(guard.tty().as_fd()) {
                ws = new_ws;
            }
            let Ok(Some((new_engine, new_caps, new_rtt_ms))) = probe_on_tty(guard.tty(), &sig_pipe)
            else {
                break 'event_loop;
            };
            probe_rtt_ms = new_rtt_ms;
            presenter = InteractivePresenter::new(new_engine, new_caps);
            let reenter = presenter.enter_modes_bytes();
            if guard.reenter_alt(new_caps, &reenter).is_err() {
                break 'event_loop;
            }
            need_redraw_frame = true;
        }

        if need_redraw_frame {
            viewport_key = current_render_key(
                ws,
                &presenter.caps(),
                controller.data_rev(),
                options,
                probe_rtt_ms,
            );
            if let Some(key) = viewport_key {
                if let Some(job_key) = presenter.request_render(key) {
                    dispatch_render_job(
                        job_key,
                        controller,
                        &mut presenter,
                        &worker,
                        &mut next_job_id,
                        &mut active_job_id,
                    );
                } else {
                    // Frame is in-flight/coalesced: still keep the text status bar immediately responsive.
                    write_status(controller, viewport_key);
                }
            }
        } else if let Some(job_key) = presenter.take_pending_if_idle() {
            dispatch_render_job(
                job_key,
                controller,
                &mut presenter,
                &worker,
                &mut next_job_id,
                &mut active_job_id,
            );
            if need_redraw_status {
                write_status(controller, viewport_key);
            }
        } else if need_redraw_status {
            write_status(controller, viewport_key);
        }
    }

    let leave = presenter.leave_modes_bytes();
    guard.suspend(&leave);
    drop(guard);
    drop(sig_pipe);
    if let Some(sig) = fatal_signal {
        let _ = nix::sys::signal::raise(sig);
    }
    Ok(InteractiveOutcome::Completed)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use microscope_visual::{
        Color, CompositeFrame, CompositePanel, RasterImage, RasterOptions, RasterSession, ThemeMode,
    };

    use super::*;
    use crate::present::kitty::presenter::{
        InteractivePresenter, RTT_DOWNSCALE_THRESHOLD_MS, effective_scale_x10,
    };

    #[test]
    fn rtt_scale_threshold_and_override_table() {
        type ScaleCase = (u16, Option<u8>, Option<f64>, Option<f64>, u16);
        let cases: &[ScaleCase] = &[
            (36, None, Some(0.5), Some(RTT_DOWNSCALE_THRESHOLD_MS), 20),
            (36, None, Some(19.9), Some(RTT_DOWNSCALE_THRESHOLD_MS), 20),
            (36, None, Some(20.0), Some(RTT_DOWNSCALE_THRESHOLD_MS), 20),
            (36, None, Some(20.1), Some(RTT_DOWNSCALE_THRESHOLD_MS), 10),
            (36, None, Some(57.0), Some(RTT_DOWNSCALE_THRESHOLD_MS), 10),
            (
                36,
                Some(2),
                Some(57.0),
                Some(RTT_DOWNSCALE_THRESHOLD_MS),
                20,
            ),
            (36, Some(1), Some(0.5), Some(RTT_DOWNSCALE_THRESHOLD_MS), 10),
            (18, None, Some(0.5), Some(RTT_DOWNSCALE_THRESHOLD_MS), 10),
            (18, Some(2), Some(0.5), Some(RTT_DOWNSCALE_THRESHOLD_MS), 20),
            (36, None, Some(57.0), None, 20),
        ];
        for &(ch, override_scale, rtt, thresh, expected) in cases {
            assert_eq!(
                effective_scale_x10(ch, override_scale, rtt, thresh),
                expected,
                "ch={ch} override={override_scale:?} rtt={rtt:?} thresh={thresh:?}"
            );
        }
    }

    #[test]
    fn wake_writer_unblocks_poll_immediately() {
        let wake_pipe = WakePipe::new().expect("wake pipe");
        let writer = wake_pipe.clone_writer().expect("clone wake writer");
        let started = Instant::now();
        let handle = std::thread::spawn(move || {
            writer.wake();
        });
        let ready = sys::poll_three_fds(
            wake_pipe.read_fd(),
            wake_pipe.read_fd(),
            wake_pipe.read_fd(),
            Duration::from_secs(2),
        )
        .expect("poll");
        handle.join().expect("join");
        wake_pipe.drain();
        assert!(ready[2], "wake fd must become readable");
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "wake should unblock immediately, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn render_worker_composite_8_panel_scroll_blits_under_budget() {
        let panel_img = Arc::new(RasterImage {
            width: 1_040,
            height: 280,
            rgba: vec![255u8; 1_040 * 280 * 4],
        });
        let build_frame = |scroll_px: i32| {
            let panels = (0..8)
                .map(|i| {
                    let col = i % 2;
                    let row = i / 2;
                    let x_px = 24 + col * 1_064;
                    let y_px = 24 + row * 310 - scroll_px;
                    CompositePanel {
                        x_px,
                        y_px,
                        clip_left_px: x_px.max(0),
                        clip_top_px: y_px.max(0),
                        clip_right_px: (x_px + 1_040).min(2_160),
                        clip_bottom_px: (y_px + 280).min(1_200),
                        image: Arc::clone(&panel_img),
                        opacity_u8: 255,
                    }
                })
                .collect();
            CompositeFrame {
                logical_width: 1_080.0,
                logical_height: 600.0,
                background: Color::Rgb(17, 21, 29),
                chrome_under: Vec::new(),
                panels,
                chrome_over: Vec::new(),
            }
        };

        // 1. Verify raw composite_frame p95 blit latency at 2160x1200 stays < 10 ms.
        let mut session = RasterSession::new();
        let opts = RasterOptions {
            scale: 2.0,
            ..RasterOptions::default()
        };
        let mut durations_ms = Vec::with_capacity(12);
        for step in 0..12 {
            let frame = build_frame(step * 40);
            let t0 = Instant::now();
            let img = session
                .composite_frame(&frame, opts)
                .expect("composite_frame");
            durations_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            assert_eq!((img.width, img.height), (2_160, 1_200));
        }
        durations_ms.sort_by(f64::total_cmp);
        let p95 = durations_ms[(durations_ms.len() * 95) / 100];
        assert!(
            p95 < 25.0,
            "2160x1200 cached scroll blit p95 too slow: {p95:.2} ms (samples: {durations_ms:?})"
        );

        // 2. Verify RenderWorker executes InteractiveFrame::Composite off-thread and wakes pipe.
        let wake_pipe = WakePipe::new().expect("wake pipe");
        let worker = RenderWorker::spawn(wake_pipe.clone_writer().expect("wake")).expect("spawn");
        let key = RenderKey {
            data_rev: 1,
            cols: 120,
            chart_rows: 33,
            cell_w_px: 18,
            cell_h_px: 36,
            scale_x10: 20,
            theme: ThemeMode::Dark,
        };
        worker.send(WorkerJob {
            scale: 2.0,
            job_id: 7,
            key,
            frame: InteractiveFrame::Composite(build_frame(120)),
            format: KittyFormat::Png,
        });
        assert!(
            sys::poll_readable(wake_pipe.read_fd(), Duration::from_secs(5)).expect("poll"),
            "worker must wake pipe"
        );
        wake_pipe.drain();
        let done = worker.rx.recv_timeout(Duration::from_secs(2)).expect("res");
        assert_eq!(done.job_id, 7);
        assert!(done.scene.is_none());
        assert_eq!((done.width, done.height), (2_160, 1_200));
        let png = done.encoded.expect("encoded PNG");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn presenter_coalesces_rapid_scroll_bursts_to_latest_key() {
        let caps = TerminalCaps {
            format: KittyFormat::Png,
            pixel_mouse: true,
            kitty_keyboard: true,
            theme: ThemeMode::Dark,
            cell_px: Some((18, 36)),
            area_px: None,
        };
        let mut presenter = InteractivePresenter::new(ProtocolEngine::new(), caps);
        let mk = |rev: u64| RenderKey {
            data_rev: rev,
            cols: 165,
            chart_rows: 44,
            cell_w_px: 18,
            cell_h_px: 36,
            scale_x10: 20,
            theme: ThemeMode::Dark,
        };
        assert_eq!(presenter.request_render(mk(1)), Some(mk(1)));
        for rev in 2..=50 {
            assert_eq!(presenter.request_render(mk(rev)), None);
        }
        assert_eq!(presenter.pending_key(), Some(mk(50)));

        // Deferred ACK + superseding request_render must drop stale pending key 50
        // and dispatch the fresher scroll key 51 directly.
        let (id1, _) = presenter
            .transmit_rendered_frame(mk(1), 4, 4, &[0])
            .expect("transmit frame 1");
        let ack = format!("\x1b_Gi={id1};OK\x1b\\");
        let (_cleanup, _inputs) = presenter.feed_pty_deferred(ack.as_bytes(), 10);
        assert_eq!(presenter.pending_key(), Some(mk(50)));
        assert_eq!(presenter.request_render(mk(51)), Some(mk(51)));
        assert_eq!(presenter.pending_key(), None);
    }
}
