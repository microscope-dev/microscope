//! Terminal visualization integration for `microscope run --visual=interactive|inline`.
//!
//! Launches [`DashboardController`] in-process over the run's own `query.sock` for
//! `--visual=interactive`, and emits a compact post-run inline Kitty chart into
//! scrollback for `--visual=inline` while preserving the target's exact exit code.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use anyhow::{Context as _, Result};
use microscope_visual::project::{DataResult, Projection};
use microscope_visual::selection::TimeIntervalNs;

use super::board::{
    DashboardController, DashboardControllerOptions, EmbeddedRunControl, RefreshPolicy,
};
use super::cross_signal::{
    executed_query_to_rows, load_correlated_profile_with_look, logs_from_query, logs_to_rows,
    spans_from_query, spans_to_waterfall_rows,
};
use super::dashboard::{
    DashboardSpec, discover_project_dashboards, load_service_health_dashboard,
    parse_and_validate_dashboard,
};
use super::run_watcher::RunSourceMode;
use super::visual::try_render_inline_projection;
use super::{QueryTarget, execute_query};
use crate::cli::profile::StacksArg;

/// Resolves the dashboard spec for `microscope run` (`--dashboard`, `.microscope/dashboards/`, or `service-health`).
pub fn load_run_dashboard_spec(dashboard: Option<&Path>) -> Result<DashboardSpec> {
    if let Some(path) = dashboard {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading dashboard {}", path.display()))?;
        return parse_and_validate_dashboard(&raw);
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let root = crate::cli::config::project_root(&cwd);
    if let Some((_, path)) = discover_project_dashboards(&root).into_iter().next()
        && let Ok(raw) = std::fs::read_to_string(&path)
        && let Ok(spec) = parse_and_validate_dashboard(&raw)
    {
        return Ok(spec);
    }
    load_service_health_dashboard()
}

/// Handle to the in-process interactive dashboard UI thread started by `microscope run --visual=interactive`.
pub struct EmbeddedDashboardHandle {
    pub stop_child: Arc<AtomicBool>,
    pub child_running: Arc<AtomicBool>,
    pub close_ui: Arc<AtomicBool>,
    pub ui_done: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl EmbeddedDashboardHandle {
    /// Spawns the interactive [`DashboardController`] pinned to the live run's `query.sock`.
    pub fn spawn(
        run_dir: PathBuf,
        sock_path: PathBuf,
        run_id: String,
        dashboard: Option<&Path>,
        stacks: StacksArg,
    ) -> Result<Self> {
        let spec = load_run_dashboard_spec(dashboard)?;
        let explicit_source = dashboard.is_some();
        let stop_child = Arc::new(AtomicBool::new(false));
        let child_running = Arc::new(AtomicBool::new(true));
        let close_ui = Arc::new(AtomicBool::new(false));
        let ui_done = Arc::new(AtomicBool::new(false));

        let target = QueryTarget::LocalUds {
            run_dir,
            sock_path,
            run_id,
        };
        let opts = DashboardControllerOptions {
            spec,
            explicit_source,
            source_mode: RunSourceMode::Pinned(target),
            service: None,
            fixed_window: None,
            initial_preset_idx: 3,
            refresh_policy: RefreshPolicy::Auto,
            scale_override: None,
            stacks,
            embedded_run: Some(EmbeddedRunControl {
                stop_child: Arc::clone(&stop_child),
                child_running: Arc::clone(&child_running),
                close_ui: Arc::clone(&close_ui),
            }),
        };

        let mut controller =
            DashboardController::new(opts).map_err(|e| anyhow::anyhow!("dashboard init: {e}"))?;
        let stop_c = Arc::clone(&stop_child);
        let done_c = Arc::clone(&ui_done);
        let thread = std::thread::Builder::new()
            .name("microscope-run-dashboard".to_owned())
            .spawn(move || {
                let _ = controller.run_interactive(None);
                // If the user quit (`q`) before the target exited, tell the supervisor to stop the child.
                stop_c.store(true, Ordering::SeqCst);
                done_c.store(true, Ordering::SeqCst);
            })?;

        Ok(Self {
            stop_child,
            child_running,
            close_ui,
            ui_done,
            thread: Some(thread),
        })
    }

    /// Marks the target process as finished so a subsequent `Ctrl-C` exits cleanly.
    pub fn mark_child_stopped(&self) {
        self.child_running.store(false, Ordering::SeqCst);
    }

    /// Programmatically closes the interactive dashboard (e.g. on child launch failure)
    /// and waits for alt-screen/termios teardown before returning.
    pub async fn close_immediately(mut self) {
        self.close_ui.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
    }

    /// Waits for the user to close the interactive dashboard (`q`).
    pub async fn wait_until_closed(mut self) {
        if let Some(handle) = self.thread.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
    }
}

impl Drop for EmbeddedDashboardHandle {
    fn drop(&mut self) {
        self.close_ui.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

const POST_RUN_SPANS_SQL: &str = "SELECT ts, duration, service, name, status, trace_id, span_id, parent_id FROM spans ORDER BY ts ASC LIMIT 120";
const POST_RUN_LOGS_SQL: &str =
    "SELECT ts, severity, service, body, trace_id, span_id FROM logs ORDER BY ts DESC LIMIT 80";
const POST_RUN_METRICS_SQL: &str = "SELECT name, service, count(*) AS points, avg(value) AS avg_value FROM metrics GROUP BY name, service ORDER BY points DESC LIMIT 30";

/// Emits a compact post-run inline Kitty chart into scrollback after `microscope run --visual=inline`
/// finishes flushing its `DuckDB` store.
pub fn emit_post_run_inline_visual(
    run_dir: &Path,
    run_id: &str,
    started_ns: i64,
    ended_ns: i64,
    stacks: StacksArg,
) -> Result<()> {
    let target = QueryTarget::LocalDuckDb {
        run_dir: run_dir.to_path_buf(),
        db_path: run_dir.join("telemetry.duckdb"),
        run_id: run_id.to_owned(),
    };
    let from_ns = started_ns.saturating_sub(1_000_000_000);
    let to_ns = ended_ns.saturating_add(1_000_000_000);
    let interval =
        TimeIntervalNs::new(i128::from(from_ns), i128::from(to_ns)).unwrap_or_else(|| {
            TimeIntervalNs {
                from_ns: i128::from(from_ns),
                to_ns: i128::from(from_ns).saturating_add(1),
            }
        });

    // 1. Prefer CPU flamegraph if profiling captured samples.
    if let Some(profile) =
        load_correlated_profile_with_look(&target, None, None, None, interval, stacks.look())
        && !profile.tree.frames.is_empty()
        && try_render_inline_projection(
            Projection::Flame,
            &BTreeMap::new(),
            &DataResult::Tree(profile.tree),
            &BTreeMap::new(),
            12,
        )?
    {
        return Ok(());
    }

    // 2. Otherwise try spans waterfall.
    if let Ok(executed) = execute_query(&target, POST_RUN_SPANS_SQL, from_ns, to_ns)
        && !executed.rows.is_empty()
    {
        let spans = spans_from_query(&executed, Some(interval));
        let rows = spans_to_waterfall_rows(&spans, Some(interval));
        if try_render_inline_projection(
            Projection::Waterfall,
            &BTreeMap::new(),
            &DataResult::Rows(rows),
            &BTreeMap::new(),
            spans.len().clamp(6, 12),
        )? {
            return Ok(());
        }
    }

    // 3. Otherwise try captured logs / child stdout+stderr.
    if let Ok(executed) = execute_query(&target, POST_RUN_LOGS_SQL, from_ns, to_ns)
        && !executed.rows.is_empty()
    {
        let logs = logs_from_query(&executed, Some(interval));
        let rows = logs_to_rows(&logs, Some(interval));
        if try_render_inline_projection(
            Projection::Logs,
            &BTreeMap::new(),
            &DataResult::Rows(rows),
            &BTreeMap::new(),
            logs.len().clamp(6, 12),
        )? {
            return Ok(());
        }
    }

    // 4. Otherwise try metrics summary table.
    if let Ok(executed) = execute_query(&target, POST_RUN_METRICS_SQL, from_ns, to_ns)
        && !executed.rows.is_empty()
    {
        let rows = executed_query_to_rows(&executed);
        let _ = try_render_inline_projection(
            Projection::Table,
            &BTreeMap::new(),
            &DataResult::Rows(rows),
            &BTreeMap::new(),
            executed.rows.len().clamp(6, 12),
        )?;
    }

    Ok(())
}

/// Waits until `external_stop` becomes `true`, or falls back to POSIX termination
/// signals when no embedded interactive dashboard owns `SIGINT`/`SIGTERM`.
pub(super) async fn wait_external_or_signal(external_stop: Option<Arc<AtomicBool>>) {
    if let Some(flag) = external_stop {
        while !flag.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        }
    } else {
        super::run_extra::wait_termination_signal().await;
    }
}

/// Waits for `wait_task` while polling `stop_flag` (set by the interactive
/// dashboard's `Ctrl-C` or `q`), cleanly stopping `child_pid` with `SIGTERM`
/// (and `SIGKILL` escalation after 2 s) when requested.
pub(super) async fn wait_for_child_with_flag(
    child_pid: u32,
    mut wait_task: tokio::task::JoinHandle<
        std::result::Result<std::process::ExitStatus, super::run_local::RunLocalError>,
    >,
    stop_flag: Arc<AtomicBool>,
) -> std::result::Result<
    (
        std::result::Result<std::process::ExitStatus, super::run_local::RunLocalError>,
        bool,
    ),
    super::run_local::RunLocalError,
> {
    let mut interrupted = false;
    let mut sent_int_at: Option<std::time::Instant> = None;
    let mut sent_term = false;
    let mut sent_kill = false;

    loop {
        tokio::select! {
            res = &mut wait_task => {
                let inner = res.context("child wait task panicked")?;
                return Ok((inner, interrupted));
            }
            () = tokio::time::sleep(std::time::Duration::from_millis(40)) => {
                if stop_flag.load(Ordering::SeqCst) {
                    interrupted = true;
                    if let Ok(pid_i32) = i32::try_from(child_pid) {
                        let pid = nix::unistd::Pid::from_raw(pid_i32);
                        match sent_int_at {
                            None => {
                                let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGINT);
                                sent_int_at = Some(std::time::Instant::now());
                            }
                            Some(t) if !sent_term && t.elapsed() >= std::time::Duration::from_millis(1_500) => {
                                let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGTERM);
                                sent_term = true;
                            }
                            Some(t) if !sent_kill && t.elapsed() >= std::time::Duration::from_secs(3) => {
                                let _ = nix::sys::signal::kill(pid, nix::sys::signal::Signal::SIGKILL);
                                sent_kill = true;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{POST_RUN_LOGS_SQL, POST_RUN_METRICS_SQL, POST_RUN_SPANS_SQL};

    #[test]
    fn post_run_inline_sql_queries_typecheck_against_schema() {
        for (label, sql) in [
            ("spans", POST_RUN_SPANS_SQL),
            ("logs", POST_RUN_LOGS_SQL),
            ("metrics", POST_RUN_METRICS_SQL),
        ] {
            let parsed = microscope_sql::parse(sql)
                .unwrap_or_else(|e| panic!("post-run {label} SQL failed to parse: {e}"));
            microscope_sql::check(parsed)
                .unwrap_or_else(|e| panic!("post-run {label} SQL failed schema check: {e}"));
        }
    }
}
