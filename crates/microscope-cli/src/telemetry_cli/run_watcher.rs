//! Restart-surviving local run lifecycle watcher (`Waiting -> Live -> Ended -> HotSwap`).
//!
//! Used by zero-flag `microscope dashboard --visual=interactive` so a companion
//! terminal HUD starts before any `microscope run` exists, auto-attaches to
//! `<run_dir>/query.sock`, falls back cleanly to read-only `telemetry.duckdb`
//! when the run stops, and hot-swaps onto the next `microscope run` while
//! retaining `prev_run_dir` for one-key differential comparison (`c`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime};

use microscope_telemetry::normalizer::TelemetryStatusSnapshot;

use crate::sys::WakeWriter;

use super::{QueryTarget, connect_socket, fetch_local_telemetry_status_full};

const WATCH_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Source configuration for [`RunWatcher`].
#[derive(Clone, Debug)]
pub enum RunSourceMode {
    /// Follow the newest run directory under `runs_dir` across restarts.
    FollowLatest { runs_dir: PathBuf },
    /// Fixed target (`--run`, `--project`, `--remote`, `--org`).
    Pinned(QueryTarget),
}

/// Active lifecycle state of the watched run/target.
#[derive(Clone, Debug)]
pub enum RunLifecycle {
    /// Zero-flag local mode before any local run directory exists.
    Waiting,
    /// Attached to a live local `microscope run` over `query.sock`.
    Live {
        target: QueryTarget,
        run_dir: PathBuf,
        run_id: String,
        dashboard_path: Option<PathBuf>,
        status: Option<Box<TelemetryStatusSnapshot>>,
    },
    /// Local run stopped; reading frozen `telemetry.duckdb` read-only.
    Ended {
        target: QueryTarget,
        run_dir: PathBuf,
        run_id: String,
    },
    /// Connected to a hosted Microscope server (`--project` / `--remote` / `--org`).
    Remote { target: QueryTarget },
}

impl RunLifecycle {
    #[must_use]
    pub const fn target(&self) -> Option<&QueryTarget> {
        match self {
            Self::Waiting => None,
            Self::Live { target, .. } | Self::Ended { target, .. } | Self::Remote { target } => {
                Some(target)
            }
        }
    }

    #[must_use]
    pub fn run_dir(&self) -> Option<&Path> {
        match self {
            Self::Live { run_dir, .. } | Self::Ended { run_dir, .. } => Some(run_dir),
            Self::Waiting | Self::Remote { .. } => None,
        }
    }

    #[must_use]
    pub fn run_id(&self) -> Option<&str> {
        match self {
            Self::Live { run_id, .. } | Self::Ended { run_id, .. } => Some(run_id),
            Self::Waiting | Self::Remote { .. } => None,
        }
    }

    #[must_use]
    pub fn dashboard_path(&self) -> Option<&Path> {
        match self {
            Self::Live { dashboard_path, .. } => dashboard_path.as_deref(),
            Self::Waiting | Self::Ended { .. } | Self::Remote { .. } => None,
        }
    }

    #[must_use]
    pub fn status_snapshot(&self) -> Option<&TelemetryStatusSnapshot> {
        match self {
            Self::Live { status, .. } => status.as_deref(),
            Self::Waiting | Self::Ended { .. } | Self::Remote { .. } => None,
        }
    }

    #[must_use]
    pub const fn is_live_local(&self) -> bool {
        matches!(self, Self::Live { .. })
    }
}

/// Snapshot of [`RunWatcher`] state shared with the UI thread.
#[derive(Clone, Debug)]
pub struct RunWatcherState {
    pub lifecycle: RunLifecycle,
    pub prev_run_dir: Option<PathBuf>,
    pub generation: u64,
}

impl RunWatcherState {
    #[must_use]
    pub const fn waiting() -> Self {
        Self {
            lifecycle: RunLifecycle::Waiting,
            prev_run_dir: None,
            generation: 0,
        }
    }
}

/// Categorized transition reported when [`scan_follow_state`] advances.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunTransition {
    AttachedLive,
    AttachedEnded,
    FellBackToEnded,
    HotSwapped,
    StatusUpdated,
}

/// Lists local run directories sorted newest-first by `(mtime, name)`.
#[must_use]
pub fn list_run_dirs_newest_first(runs_dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(runs_dir) else {
        return Vec::new();
    };
    let mut entries: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if !path.join("telemetry.duckdb").exists() && !path.join("query.sock").exists() {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let name = entry.file_name().to_string_lossy().into_owned();
        entries.push((mtime, name, path));
    }
    entries.sort_by(|a, b| (b.0, &b.1).cmp(&(a.0, &a.1)));
    entries.into_iter().map(|(_, _, p)| p).collect()
}

fn probe_run_dir(run_dir: &Path) -> Option<RunLifecycle> {
    let run_id = run_dir
        .file_name()
        .map_or_else(|| "local".to_owned(), |n| n.to_string_lossy().into_owned());
    let sock_path = run_dir.join("query.sock");
    if sock_path.exists() && connect_socket(&sock_path).is_ok() {
        let target = QueryTarget::LocalUds {
            run_dir: run_dir.to_path_buf(),
            sock_path,
            run_id: run_id.clone(),
        };
        let full = fetch_local_telemetry_status_full(&target);
        let (status, dashboard_path) = match full {
            Some(st) => (
                Some(Box::new(st.snapshot)),
                st.dashboard_path.map(PathBuf::from),
            ),
            None => (None, None),
        };
        return Some(RunLifecycle::Live {
            target,
            run_dir: run_dir.to_path_buf(),
            run_id,
            dashboard_path,
            status,
        });
    }
    let db_path = run_dir.join("telemetry.duckdb");
    if db_path.is_file() {
        let target = QueryTarget::LocalDuckDb {
            run_dir: run_dir.to_path_buf(),
            db_path,
            run_id: run_id.clone(),
        };
        return Some(RunLifecycle::Ended {
            target,
            run_dir: run_dir.to_path_buf(),
            run_id,
        });
    }
    None
}

/// Evaluates one synchronous poll step of [`RunSourceMode::FollowLatest`].
///
/// Prefers any live UDS run over stopped runs so a freshly started `microscope run`
/// triggers immediate hot-swap even if filesystem mtime granularity ties.
pub fn poll_follow_once(runs_dir: &Path, state: &mut RunWatcherState) -> Option<RunTransition> {
    let dirs = list_run_dirs_newest_first(runs_dir);
    let mut live_candidate: Option<(PathBuf, RunLifecycle)> = None;
    let mut newest_candidate: Option<(PathBuf, RunLifecycle)> = None;

    for dir in &dirs {
        let Some(lc) = probe_run_dir(dir) else {
            continue;
        };
        if newest_candidate.is_none() {
            newest_candidate = Some((dir.clone(), lc.clone()));
        }
        if lc.is_live_local() {
            live_candidate = Some((dir.clone(), lc));
            break;
        }
    }

    let (chosen_dir, chosen_lc) = live_candidate.or(newest_candidate)?;

    // Remember the second-newest run as `prev_run_dir` if we have never seen a hot-swap yet.
    if state.prev_run_dir.is_none() {
        state.prev_run_dir = dirs.iter().find(|d| *d != &chosen_dir).cloned();
    }

    let current_dir = state.lifecycle.run_dir().map(Path::to_path_buf);
    match (&state.lifecycle, &chosen_lc) {
        (RunLifecycle::Waiting, RunLifecycle::Live { .. }) => {
            state.lifecycle = chosen_lc;
            state.generation = state.generation.saturating_add(1);
            Some(RunTransition::AttachedLive)
        }
        (RunLifecycle::Waiting, RunLifecycle::Ended { .. }) => {
            state.lifecycle = chosen_lc;
            state.generation = state.generation.saturating_add(1);
            Some(RunTransition::AttachedEnded)
        }
        (
            RunLifecycle::Live {
                run_dir: cur,
                status: old_status,
                dashboard_path: old_dash,
                ..
            },
            RunLifecycle::Live {
                run_dir: next,
                status: new_status,
                dashboard_path: new_dash,
                ..
            },
        ) if cur == next => {
            let sig_changed = old_status.as_ref().map(|s| &s.signal_freshness_ns)
                != new_status.as_ref().map(|s| &s.signal_freshness_ns)
                || old_dash != new_dash;
            state.lifecycle = chosen_lc;
            sig_changed.then_some(RunTransition::StatusUpdated)
        }
        (RunLifecycle::Live { run_dir: cur, .. }, RunLifecycle::Ended { run_dir: next, .. })
            if cur == next =>
        {
            state.lifecycle = chosen_lc;
            state.generation = state.generation.saturating_add(1);
            Some(RunTransition::FellBackToEnded)
        }
        (RunLifecycle::Ended { run_dir: cur, .. }, RunLifecycle::Ended { run_dir: next, .. })
            if cur == next =>
        {
            None
        }
        _ => {
            if let Some(prev) = current_dir
                && prev != chosen_dir
            {
                state.prev_run_dir = Some(prev);
            }
            state.lifecycle = chosen_lc;
            state.generation = state.generation.saturating_add(1);
            Some(RunTransition::HotSwapped)
        }
    }
}

/// Evaluates one poll step for a pinned local run (detecting UDS -> `DuckDB` stop).
pub fn poll_pinned_local_once(state: &mut RunWatcherState) -> Option<RunTransition> {
    let RunLifecycle::Live {
        run_dir,
        status: old_status,
        dashboard_path: old_dash,
        ..
    } = &state.lifecycle
    else {
        return None;
    };
    let dir = run_dir.clone();
    let old_sig = old_status.as_ref().map(|s| s.signal_freshness_ns.clone());
    let old_dash_owned = old_dash.clone();
    let next = probe_run_dir(&dir)?;
    match &next {
        RunLifecycle::Ended { .. } => {
            state.lifecycle = next;
            state.generation = state.generation.saturating_add(1);
            Some(RunTransition::FellBackToEnded)
        }
        RunLifecycle::Live {
            status,
            dashboard_path,
            ..
        } => {
            let sig_changed = status.as_ref().map(|s| &s.signal_freshness_ns) != old_sig.as_ref()
                || dashboard_path != &old_dash_owned;
            state.lifecycle = next;
            sig_changed.then_some(RunTransition::StatusUpdated)
        }
        RunLifecycle::Waiting | RunLifecycle::Remote { .. } => None,
    }
}

/// Background lifecycle watcher signaling [`WakeWriter`] on run transitions.
pub struct RunWatcher {
    state: Arc<Mutex<RunWatcherState>>,
    stop_tx: Option<mpsc::Sender<()>>,
    handle: Option<JoinHandle<()>>,
}

impl RunWatcher {
    /// Creates an initialized watcher (performs one immediate synchronous scan).
    #[must_use]
    pub fn new(mode: RunSourceMode, wake: Option<Arc<WakeWriter>>) -> Self {
        let mut initial = RunWatcherState::waiting();
        match &mode {
            RunSourceMode::FollowLatest { runs_dir } => {
                let _ = poll_follow_once(runs_dir, &mut initial);
            }
            RunSourceMode::Pinned(target) => {
                initial.lifecycle = match target {
                    QueryTarget::LocalUds { run_dir, .. }
                    | QueryTarget::LocalDuckDb { run_dir, .. } => probe_run_dir(run_dir)
                        .unwrap_or_else(|| RunLifecycle::Ended {
                            target: target.clone(),
                            run_dir: run_dir.clone(),
                            run_id: run_dir.file_name().map_or_else(
                                || "local".to_owned(),
                                |n| n.to_string_lossy().into_owned(),
                            ),
                        }),
                    QueryTarget::Remote { .. } => RunLifecycle::Remote {
                        target: target.clone(),
                    },
                };
                initial.generation = 1;
            }
        }

        let state = Arc::new(Mutex::new(initial));
        let needs_thread = matches!(
            mode,
            RunSourceMode::FollowLatest { .. }
                | RunSourceMode::Pinned(QueryTarget::LocalUds { .. })
        );

        let (stop_tx, handle) = if needs_thread {
            let (tx, rx) = mpsc::channel::<()>();
            let state_c = Arc::clone(&state);
            let h = std::thread::Builder::new()
                .name("microscope-run-watcher".to_owned())
                .spawn(move || {
                    loop {
                        match rx.recv_timeout(WATCH_POLL_INTERVAL) {
                            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(mpsc::RecvTimeoutError::Timeout) => {}
                        }
                        let mut candidate = state_c
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        // Probe filesystem / UDS outside the mutex so UI `snapshot()` never blocks.
                        let transition = match &mode {
                            RunSourceMode::FollowLatest { runs_dir } => {
                                poll_follow_once(runs_dir, &mut candidate)
                            }
                            RunSourceMode::Pinned(_) => poll_pinned_local_once(&mut candidate),
                        };
                        if transition.is_some() {
                            *state_c
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = candidate;
                            if let Some(ref w) = wake {
                                w.wake();
                            }
                        }
                    }
                })
                .ok();
            (Some(tx), h)
        } else {
            (None, None)
        };

        Self {
            state,
            stop_tx,
            handle,
        }
    }

    /// Returns a cloned snapshot of the latest watcher state.
    #[must_use]
    pub fn snapshot(&self) -> RunWatcherState {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl Drop for RunWatcher {
    fn drop(&mut self) {
        self.stop_tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::sync::broadcast;

    use super::*;
    use crate::local_store::LocalStore;
    use crate::telemetry_cli::uds_server::UdsServerHandle;

    #[test]
    fn follow_state_machine_waiting_live_ended_hotswap_preserves_prev_run() {
        let base = std::env::temp_dir().join(format!(
            "microscope-run-watcher-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("create runs root");

        let mut state = RunWatcherState::waiting();
        assert!(matches!(state.lifecycle, RunLifecycle::Waiting));
        assert_eq!(poll_follow_once(&base, &mut state), None);

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");

        // Run #1 starts live with UDS + telemetry.duckdb
        let run1 = base.join("20270101-000001-run1");
        std::fs::create_dir_all(&run1).expect("run1");
        let store1 = Arc::new(Mutex::new(
            LocalStore::open(&run1.join("telemetry.duckdb")).expect("db1"),
        ));
        let (tx1, _) = broadcast::channel(8);
        let uds1 = rt.block_on(async {
            UdsServerHandle::spawn(&run1.join("query.sock"), store1, tx1).expect("uds1")
        });

        assert_eq!(
            poll_follow_once(&base, &mut state),
            Some(RunTransition::AttachedLive)
        );
        assert!(state.lifecycle.is_live_local());
        assert_eq!(state.lifecycle.run_dir(), Some(run1.as_path()));
        assert_eq!(state.prev_run_dir, None);

        // Run #1 stops -> falls back cleanly to Ended(DuckDB) without clearing state
        rt.block_on(uds1.stop());
        assert_eq!(
            poll_follow_once(&base, &mut state),
            Some(RunTransition::FellBackToEnded)
        );
        assert!(matches!(state.lifecycle, RunLifecycle::Ended { .. }));
        assert_eq!(state.lifecycle.run_dir(), Some(run1.as_path()));

        // Run #2 starts live -> HotSwap onto Run #2 while retaining Run #1 as prev_run_dir
        let run2 = base.join("20270101-000002-run2");
        std::fs::create_dir_all(&run2).expect("run2");
        let store2 = Arc::new(Mutex::new(
            LocalStore::open(&run2.join("telemetry.duckdb")).expect("db2"),
        ));
        let (tx2, _) = broadcast::channel(8);
        let uds2 = rt.block_on(async {
            UdsServerHandle::spawn(&run2.join("query.sock"), store2, tx2).expect("uds2")
        });

        assert_eq!(
            poll_follow_once(&base, &mut state),
            Some(RunTransition::HotSwapped)
        );
        assert!(state.lifecycle.is_live_local());
        assert_eq!(state.lifecycle.run_dir(), Some(run2.as_path()));
        assert_eq!(state.prev_run_dir.as_deref(), Some(run1.as_path()));

        rt.block_on(uds2.stop());
        let _ = std::fs::remove_dir_all(&base);
    }
}
