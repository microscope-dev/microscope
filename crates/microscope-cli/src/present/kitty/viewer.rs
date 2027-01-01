//! Live interactive alt-screen Kitty terminal viewer, RAII [`TerminalGuard`],
//! and off-thread render worker thread.

use std::io::{self, Write as _};
use std::os::fd::AsFd as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, mpsc};
use std::time::{Duration, Instant};

use microscope_visual::{RasterOptions, RasterSession, ResolvedScene, ThemeMode};

use crate::sys::{
    self, InteractiveSignal, RawModeGuard, SignalPipe, TtyWindowSize, WakePipe, WakeWriter,
};

use super::encode::{KittyFormat, encode_leave_alt_modes};
use super::engine::{EngineEvent, PROBE_TIMEOUT_MS, ProbeOutcome, ProtocolEngine, TerminalCaps};
use super::inline::inline_tty_preflight;
use super::parser::{KeyEvent, MouseEvent, TermEvent};
use super::presenter::{
    InteractivePresenter, RenderKey, STATUS_ROWS, map_mouse_to_logical, resolve_cell_metrics,
};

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

    /// Called when the worker frame produced for `job_id` becomes active on screen.
    fn on_frame_activated(&mut self, _job_id: u64) {}

    /// Current monotonic data revision (incremented whenever zoom/scroll/selection/data changes).
    fn data_rev(&self) -> u64;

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
        let mut stdout = io::stdout().lock();
        stdout.write_all(enter_bytes)?;
        stdout.flush()?;
        teardown.active.store(true, Ordering::SeqCst);
        if let Ok(mut slot) = ACTIVE_TEARDOWN.lock() {
            *slot = Some(Arc::clone(&teardown));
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
    scene: ResolvedScene,
    format: KittyFormat,
}

struct WorkerResult {
    job_id: u64,
    key: RenderKey,
    scene: ResolvedScene,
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
                while let Ok(job) = job_rx.recv() {
                    let opts = RasterOptions {
                        scale: job.scale,
                        ..RasterOptions::default()
                    };
                    let outcome = session.rasterize_scene(&job.scene, opts).and_then(|img| {
                        let encoded = match job.format {
                            KittyFormat::Png => {
                                microscope_visual::encode_rgba_png(img.width, img.height, &img.rgba)
                            }
                            KittyFormat::ZlibRgba => microscope_visual::encode_rgba_zlib(&img.rgba),
                        }?;
                        Ok((img.width, img.height, encoded))
                    });
                    let res = match outcome {
                        Ok((width, height, encoded)) => WorkerResult {
                            job_id: job.job_id,
                            key: job.key,
                            scene: job.scene,
                            width,
                            height,
                            encoded: Some(encoded),
                        },
                        Err(_) => WorkerResult {
                            job_id: job.job_id,
                            key: job.key,
                            scene: job.scene,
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

fn probe_on_tty(tty: &std::fs::File) -> io::Result<Option<(ProtocolEngine, TerminalCaps)>> {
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
            return Ok(match outcome {
                ProbeOutcome::Supported(caps) => Some((engine, caps)),
                ProbeOutcome::Unsupported => None,
            });
        }
        let remaining = deadline.saturating_sub(elapsed);
        if remaining.is_zero() {
            return Ok(None);
        }
        match sys::poll_readable(tty.as_fd(), remaining) {
            Ok(false) => continue,
            Ok(true) => {}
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
            return Ok(Some((engine, caps)));
        }
    }
}

fn current_render_key(ws: TtyWindowSize, caps: &TerminalCaps, data_rev: u64) -> Option<RenderKey> {
    if ws.cols < 10 || ws.rows <= STATUS_ROWS {
        return None;
    }
    let chart_rows = ws.rows.saturating_sub(STATUS_ROWS);
    let (cell_px_x, cell_px_y, scale_x10) =
        resolve_cell_metrics(ws.cols, ws.rows, ws.xpixel, ws.ypixel, caps);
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
    let (w, h, mut scale) = key.logical_viewport();
    *next_job_id = next_job_id.saturating_add(1);
    let job_id = *next_job_id;
    if let Ok(Some(mut scene)) = controller.build_scene(job_id, w, h, key.theme) {
        *active_job_id = Some(job_id);
        let mut key = key;
        if C::FIT_SCENE {
            let cell = (f64::from(key.cell_w_px), f64::from(key.cell_h_px));
            (key.cols, key.chart_rows, scale) =
                super::fit_scene(&mut scene, key.cols, key.chart_rows, cell);
        }
        worker.send(WorkerJob {
            scale,
            job_id,
            key,
            scene,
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

fn write_status<C: InteractiveController>(controller: &C, viewport_key: Option<RenderKey>) {
    let Some(key) = viewport_key else {
        return;
    };
    let (l1, l2) = controller.status_lines();
    let bytes =
        InteractivePresenter::status_strip_bytes(key.chart_rows, key.cols, &l1, l2.as_deref());
    let _ = write_stdout_bytes(&bytes);
}

/// Runs the interactive alt-screen Kitty terminal viewer for `controller`.
///
/// Falls back cleanly to [`InteractiveOutcome::Fallback`] if stdout is not a
/// foreground TTY, `TERM=dumb`, the terminal pane is too small, or the `150 ms`
/// Kitty graphics capability probe fails.
#[expect(
    clippy::too_many_lines,
    reason = "single-threaded event loop coordinating TTY input, POSIX signals, and render worker"
)]
pub fn run_interactive_viewer<C: InteractiveController>(
    controller: &mut C,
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

    let Ok(raw_guard) = RawModeGuard::enter(tty.as_fd()) else {
        return Ok(InteractiveOutcome::Fallback);
    };

    let Some((engine, caps)) = probe_on_tty(&tty)? else {
        drop(raw_guard);
        return Ok(InteractiveOutcome::Fallback);
    };

    // Install signal handlers before entering alt-screen so SIGINT/SIGTERM always run Drop.
    let sig_pipe = SignalPipe::install()?;
    let wake_pipe = WakePipe::new()?;
    let worker = RenderWorker::spawn(wake_pipe.clone_writer()?)?;

    let mut presenter = InteractivePresenter::new(engine, caps);
    let enter_bytes = presenter.enter_modes_bytes();
    let guard = TerminalGuard::enter(tty, raw_guard, caps, &enter_bytes)?;

    let started = Instant::now();
    let mut active_scene: Option<ResolvedScene> = None;
    let Some(initial_key) = current_render_key(ws, &presenter.caps(), controller.data_rev()) else {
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
    let mut received_sigterm = false;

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
                        if write_stdout_bytes(&wire).is_err() {
                            break 'event_loop;
                        }
                        controller.on_frame_activated(done.job_id);
                        active_scene = Some(done.scene);
                        displayed_scene_key = done.key;
                        write_status(controller, viewport_key);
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
                    InteractiveSignal::Int => break 'event_loop,
                    InteractiveSignal::Term => {
                        received_sigterm = true;
                        break 'event_loop;
                    }
                    InteractiveSignal::Winch => {
                        if let Ok(new_ws) = sys::tty_window_size(guard.tty().as_fd()) {
                            ws = new_ws;
                            let mut c = presenter.caps();
                            c.cell_px = None;
                            c.area_px = None;
                            presenter.update_caps(c);
                            viewport_key =
                                current_render_key(ws, &presenter.caps(), controller.data_rev());
                            let _ = write_stdout_bytes(b"\x1b[16t");
                            need_redraw_frame = true;
                        }
                    }
                    InteractiveSignal::Tstp => need_suspend = true,
                    InteractiveSignal::Cont => need_redraw_frame = true,
                }
            }
        }

        // 3. Handle TTY replies and keyboard/mouse input.
        let mut events = Vec::new();
        if ready[0] {
            match sys::read_fd(guard.tty().as_fd(), &mut read_buf) {
                Ok(0) => break 'event_loop,
                Ok(n) => {
                    if let Some(slice) = read_buf.get(..n) {
                        let now_ms =
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                        let (cleanup, next_job, inputs) = presenter.feed_pty(slice, now_ms);
                        if !cleanup.is_empty() {
                            let _ = write_stdout_bytes(&cleanup);
                        }
                        guard.sync_owned_ids(presenter.owned_ids());
                        if let Some(job_key) = next_job {
                            dispatch_render_job(
                                job_key,
                                controller,
                                &mut presenter,
                                &worker,
                                &mut next_job_id,
                                &mut active_job_id,
                            );
                        }
                        events.extend(inputs);
                        esc_deadline = if presenter.has_pending_esc() {
                            Some(Instant::now() + ESC_FLUSH_TIMEOUT)
                        } else {
                            None
                        };
                    }
                }
                Err(e)
                    if e.kind() == io::ErrorKind::Interrupted
                        || e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => break 'event_loop,
            }
        } else if let Some(dl) = esc_deadline
            && Instant::now() >= dl
        {
            esc_deadline = None;
            events.extend(presenter.flush_pending_esc());
        }

        for ev in events {
            match ev {
                TermEvent::Key(KeyEvent::Ctrl('c')) => break 'event_loop,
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
            let Ok(Some((new_engine, new_caps))) = probe_on_tty(guard.tty()) else {
                break 'event_loop;
            };
            presenter = InteractivePresenter::new(new_engine, new_caps);
            let reenter = presenter.enter_modes_bytes();
            if guard.reenter_alt(new_caps, &reenter).is_err() {
                break 'event_loop;
            }
            need_redraw_frame = true;
        }

        if need_redraw_frame {
            viewport_key = current_render_key(ws, &presenter.caps(), controller.data_rev());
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
                }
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
    if received_sigterm {
        let _ = nix::sys::signal::raise(nix::sys::signal::Signal::SIGTERM);
    }
    Ok(InteractiveOutcome::Completed)
}
