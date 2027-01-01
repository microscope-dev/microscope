//! Deduplicated concurrent query worker pool for terminal dashboards.
//!
//! Runs up to 4 concurrent SQL / profile queries per generation, deduplicates
//! identical panel queries (`flame` + `functions` share one `/api/query/flame`
//! or local `.usprof` load), cancels stale generations immediately, aborts
//! sibling reads on HTTP 401/403/404, honors HTTP 429 retry hints, and wakes
//! the UI event loop via [`WakeWriter`] as each panel lands.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use microscope_visual::selection::TimeIntervalNs;
use microscope_visual::tree::{ProfileFrame, ProfileTree};

use crate::sys::WakeWriter;

use super::cross_signal::{CorrelatedProfile, load_correlated_profile};
use super::dashboard::load_panel_profile;
use super::{ExecutedQuery, QueryTarget, execute_query};

/// Maximum concurrent panel query worker threads (matching web concurrency caps).
pub const MAX_CONCURRENT_QUERIES: usize = 4;

/// Canonical deduplication key for a dashboard panel query.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum QueryKey {
    Sql {
        sql: String,
        from_ns: i64,
        to_ns: i64,
    },
    Profile {
        service: Option<String>,
        from_ns: i128,
        to_ns: i128,
        selection_fn: Option<String>,
        compare_prev: Option<PathBuf>,
    },
}

/// Completed panel payload returned by [`QueryPool`].
#[derive(Clone, Debug)]
pub enum PanelData {
    Sql(ExecutedQuery),
    Profile(CorrelatedProfile),
    Empty,
}

/// Categorized query failure for retry, backoff, or sibling-abort handling.
#[derive(Clone, Debug)]
pub enum QueryFailure {
    Transient(String),
    RateLimited {
        retry_after: Duration,
        message: String,
    },
    FatalAuth(String),
}

/// Completion delivered from a worker thread to [`DashboardController`].
#[derive(Clone, Debug)]
pub struct QueryCompletion {
    pub generation: u64,
    pub key: QueryKey,
    pub result: Result<PanelData, QueryFailure>,
}

struct QueuedTask {
    generation: u64,
    target: QueryTarget,
    key: QueryKey,
}

struct PoolShared {
    queue: VecDeque<QueuedTask>,
    shutdown: bool,
    aborted_generation: u64,
}

/// Background deduplicated query pool with generation cancellation.
pub struct QueryPool {
    shared: Arc<(Mutex<PoolShared>, Condvar)>,
    current_gen: Arc<AtomicU64>,
    in_flight_keys: BTreeSet<QueryKey>,
    rx: mpsc::Receiver<QueryCompletion>,
    workers: Vec<JoinHandle<()>>,
    rate_limit_until: Option<Instant>,
    fatal_error: Option<String>,
}

impl QueryPool {
    /// Spawns a bounded worker pool that wakes `wake` after every completed query.
    #[must_use]
    pub fn new(wake: Option<&Arc<WakeWriter>>) -> Self {
        let shared = Arc::new((
            Mutex::new(PoolShared {
                queue: VecDeque::new(),
                shutdown: false,
                aborted_generation: 0,
            }),
            Condvar::new(),
        ));
        let current_gen = Arc::new(AtomicU64::new(0));
        let (tx, rx) = mpsc::channel::<QueryCompletion>();
        let mut workers = Vec::with_capacity(MAX_CONCURRENT_QUERIES);

        for idx in 0..MAX_CONCURRENT_QUERIES {
            let shared_c = Arc::clone(&shared);
            let gen_c = Arc::clone(&current_gen);
            let tx_c = tx.clone();
            let wake_c = wake.cloned();
            if let Ok(handle) = std::thread::Builder::new()
                .name(format!("microscope-board-q{idx}"))
                .spawn(move || {
                    worker_loop(&shared_c, &gen_c, &tx_c, wake_c.as_deref());
                })
            {
                workers.push(handle);
            }
        }

        Self {
            shared,
            current_gen,
            in_flight_keys: BTreeSet::new(),
            rx,
            workers,
            rate_limit_until: None,
            fatal_error: None,
        }
    }

    /// Starts a new query generation, dropping all unstarted tasks from older generations.
    pub fn begin_generation(&mut self) -> u64 {
        let next = self.current_gen.fetch_add(1, Ordering::SeqCst) + 1;
        self.in_flight_keys.clear();
        self.fatal_error = None;
        let (lock, _) = &*self.shared;
        let mut guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.queue.retain(|task| task.generation >= next);
        next
    }

    #[must_use]
    pub fn current_generation(&self) -> u64 {
        self.current_gen.load(Ordering::SeqCst)
    }

    /// Submits a deduplicated query for the current generation. Returns `true` if queued.
    pub fn submit(&mut self, generation: u64, target: QueryTarget, key: QueryKey) -> bool {
        if generation != self.current_generation() {
            return false;
        }
        if let Some(until) = self.rate_limit_until
            && Instant::now() < until
        {
            return false;
        }
        if !self.in_flight_keys.insert(key.clone()) {
            return false;
        }
        let (lock, cvar) = &*self.shared;
        lock.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .queue
            .push_back(QueuedTask {
                generation,
                target,
                key,
            });
        cvar.notify_one();
        true
    }

    /// Drains all completed queries for the active generation (discarding stale ones).
    pub fn drain_completions(&mut self) -> Vec<QueryCompletion> {
        let active = self.current_generation();
        let mut out = Vec::new();
        while let Ok(done) = self.rx.try_recv() {
            if done.generation != active {
                continue;
            }
            self.in_flight_keys.remove(&done.key);
            match &done.result {
                Err(QueryFailure::RateLimited { retry_after, .. }) => {
                    self.rate_limit_until = Some(Instant::now() + *retry_after);
                }
                Err(QueryFailure::FatalAuth(msg)) => {
                    self.fatal_error = Some(msg.clone());
                    // Sibling queued tasks in this generation were dropped by the worker.
                    self.in_flight_keys.clear();
                }
                Ok(_) | Err(QueryFailure::Transient(_)) => {}
            }
            out.push(done);
        }
        out
    }

    #[must_use]
    pub fn has_in_flight(&self) -> bool {
        !self.in_flight_keys.is_empty()
    }

    #[must_use]
    pub fn fatal_error(&self) -> Option<&str> {
        self.fatal_error.as_deref()
    }
}

impl Drop for QueryPool {
    fn drop(&mut self) {
        self.current_gen.fetch_add(1, Ordering::SeqCst);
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
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

fn worker_loop(
    shared: &(Mutex<PoolShared>, Condvar),
    current_gen: &AtomicU64,
    tx: &mpsc::Sender<QueryCompletion>,
    wake: Option<&WakeWriter>,
) {
    let (lock, cvar) = shared;
    loop {
        let task = {
            let mut guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if guard.shutdown {
                    return;
                }
                if let Some(t) = guard.queue.pop_front() {
                    let active = current_gen.load(Ordering::SeqCst);
                    if t.generation < active || t.generation <= guard.aborted_generation {
                        continue;
                    }
                    break t;
                }
                guard = cvar
                    .wait(guard)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };

        if task.generation < current_gen.load(Ordering::SeqCst) {
            continue;
        }
        let result = execute_task(&task.target, &task.key);
        if matches!(result, Err(QueryFailure::FatalAuth(_))) {
            let mut guard = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.aborted_generation = guard.aborted_generation.max(task.generation);
            guard.queue.retain(|q| q.generation > task.generation);
        }
        if task.generation == current_gen.load(Ordering::SeqCst) {
            let _ = tx.send(QueryCompletion {
                generation: task.generation,
                key: task.key,
                result,
            });
            if let Some(w) = wake {
                w.wake();
            }
        }
    }
}

fn parse_retry_after_secs(lower: &str) -> Option<u64> {
    let idx = lower.find("retry-after")?;
    let rest = lower.get(idx + "retry-after".len()..)?;
    let digits: String = rest
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse::<u64>().ok().filter(|&s| s > 0)
}

fn classify_error(err: &anyhow::Error) -> QueryFailure {
    let msg = format!("{err:#}");
    let lower = msg.to_ascii_lowercase();
    let is_fatal_http = [
        "(401)",
        "(403)",
        "(404)",
        "status 401",
        "status 403",
        "status 404",
        "http 401",
        "http 403",
        "http 404",
        "unauthorized",
        "forbidden",
    ]
    .iter()
    .any(|pat| lower.contains(pat));
    if is_fatal_http {
        return QueryFailure::FatalAuth(msg);
    }
    if lower.contains("(429)")
        || lower.contains("status 429")
        || lower.contains("http 429")
        || lower.contains("too many requests")
    {
        let secs = parse_retry_after_secs(&lower).unwrap_or(5).min(120);
        return QueryFailure::RateLimited {
            retry_after: Duration::from_secs(secs),
            message: msg,
        };
    }
    QueryFailure::Transient(msg)
}

fn execute_task(target: &QueryTarget, key: &QueryKey) -> Result<PanelData, QueryFailure> {
    match key {
        QueryKey::Sql {
            sql,
            from_ns,
            to_ns,
        } => match execute_query(target, sql, *from_ns, *to_ns) {
            Ok(executed) => {
                if executed.rows.is_empty() {
                    Ok(PanelData::Empty)
                } else {
                    Ok(PanelData::Sql(executed))
                }
            }
            Err(err) => Err(classify_error(&err)),
        },
        QueryKey::Profile {
            service,
            from_ns,
            to_ns,
            selection_fn,
            compare_prev,
        } => {
            let interval =
                TimeIntervalNs::new(*from_ns, *to_ns).unwrap_or_else(|| TimeIntervalNs {
                    from_ns: *from_ns,
                    to_ns: from_ns.saturating_add(1),
                });
            match load_panel_profile(
                target,
                service.as_deref(),
                interval,
                selection_fn.as_deref(),
            ) {
                Ok(Some(mut head)) => {
                    if let Some(prev_dir) = compare_prev {
                        let prev_target = QueryTarget::LocalDuckDb {
                            run_dir: prev_dir.clone(),
                            db_path: prev_dir.join("telemetry.duckdb"),
                            run_id: "prev".to_owned(),
                        };
                        let wide = TimeIntervalNs::new(0, i128::from(i64::MAX)).unwrap_or(interval);
                        if let Some(base) = load_correlated_profile(
                            &prev_target,
                            service.as_deref(),
                            None,
                            None,
                            wide,
                        ) {
                            head = diff_correlated_profiles(&head, &base);
                        }
                    }
                    Ok(PanelData::Profile(head))
                }
                Ok(None) => Ok(PanelData::Empty),
                Err(err) => Err(classify_error(&err)),
            }
        }
    }
}

/// Computes a differential [`CorrelatedProfile`] by attaching baseline inclusive
/// weights from `base` onto matching call-stack paths in `head` (plus base-only paths).
#[must_use]
pub fn diff_correlated_profiles(
    head: &CorrelatedProfile,
    base: &CorrelatedProfile,
) -> CorrelatedProfile {
    let base_paths = stack_path_weights(&base.tree.frames);
    let mut head_path_idx: BTreeMap<Vec<String>, usize> = BTreeMap::new();

    let mut out_frames = Vec::with_capacity(head.tree.frames.len() + base.tree.frames.len() / 2);
    for (idx, f) in head.tree.frames.iter().enumerate() {
        let path = frame_stack_path(&head.tree.frames, idx);
        head_path_idx.entry(path.clone()).or_insert(idx);
        let base_inc = base_paths.get(&path).copied().unwrap_or(0.0);
        let mut cloned = f.clone();
        cloned.baseline = Some(base_inc);
        out_frames.push(cloned);
    }

    // Append base-only paths in O(N) so removed hotspots appear in differential charts.
    let mut base_idx_map: Vec<Option<usize>> = vec![None; base.tree.frames.len()];
    for (idx, bf) in base.tree.frames.iter().enumerate() {
        let path = frame_stack_path(&base.tree.frames, idx);
        if let Some(&existing) = head_path_idx.get(&path) {
            if let Some(slot) = base_idx_map.get_mut(idx) {
                *slot = Some(existing);
            }
            continue;
        }
        let parent = bf
            .parent
            .and_then(|p| base_idx_map.get(p).copied().flatten());
        let new_idx = out_frames.len();
        if let Some(slot) = base_idx_map.get_mut(idx) {
            *slot = Some(new_idx);
        }
        out_frames.push(ProfileFrame {
            key: format!("b{new_idx}"),
            name: bf.name.clone(),
            parent,
            depth: bf.depth,
            self_weight: 0.0,
            inclusive: 0.0,
            baseline: Some(bf.inclusive),
        });
    }

    CorrelatedProfile {
        tree: ProfileTree {
            frames: out_frames,
            functions: None,
            ..head.tree.clone()
        },
        sample_count: head.sample_count,
        service: head.service.clone(),
        interval_ns: head.interval_ns,
    }
}

fn frame_stack_path(frames: &[ProfileFrame], mut idx: usize) -> Vec<String> {
    let mut rev = Vec::new();
    let mut guard = 0usize;
    while let Some(f) = frames.get(idx) {
        rev.push(f.name.clone());
        guard += 1;
        if guard > 256 {
            break;
        }
        let Some(p) = f.parent else {
            break;
        };
        if p == idx {
            break;
        }
        idx = p;
    }
    rev.reverse();
    rev
}

fn stack_path_weights(frames: &[ProfileFrame]) -> BTreeMap<Vec<String>, f64> {
    let mut map = BTreeMap::new();
    for (idx, f) in frames.iter().enumerate() {
        let path = frame_stack_path(frames, idx);
        *map.entry(path).or_insert(0.0) += f.inclusive;
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{WakePipe, poll_readable};

    #[test]
    fn query_pool_deduplicates_cancels_stale_and_wakes_on_completion() {
        let wake_pipe = WakePipe::new().expect("wake pipe");
        let wake = Arc::new(wake_pipe.clone_writer().expect("writer"));
        let mut pool = QueryPool::new(Some(&wake));

        let gen1 = pool.begin_generation();
        let target = QueryTarget::LocalDuckDb {
            run_dir: PathBuf::from("/nonexistent-microscope-test-run"),
            db_path: PathBuf::from("/nonexistent-microscope-test-run/telemetry.duckdb"),
            run_id: "test".to_owned(),
        };
        let key = QueryKey::Profile {
            service: None,
            from_ns: 0,
            to_ns: 1_000_000,
            selection_fn: None,
            compare_prev: None,
        };
        assert!(pool.submit(gen1, target.clone(), key.clone()));
        // Duplicate key in same generation must be deduplicated.
        assert!(!pool.submit(gen1, target, key));

        assert!(
            poll_readable(wake_pipe.read_fd(), Duration::from_secs(5)).expect("poll"),
            "query pool must wake pipe on completion"
        );
        wake_pipe.drain();
        let done = pool.drain_completions();
        assert_eq!(done.len(), 1);
        assert!(matches!(
            done.first().map(|d| &d.result),
            Some(Ok(PanelData::Empty))
        ));
    }

    #[test]
    fn diff_correlated_profiles_attaches_baseline_and_base_only_frames() {
        let iv = TimeIntervalNs::new(0, 1_000).expect("iv");
        let head = CorrelatedProfile {
            tree: ProfileTree {
                frames: vec![ProfileFrame {
                    key: "f0".to_owned(),
                    name: "handle_req".to_owned(),
                    parent: None,
                    depth: 0,
                    self_weight: 50.0,
                    inclusive: 100.0,
                    baseline: None,
                }],
                unit: "nanoseconds".to_owned(),
                from_ns: None,
                to_ns: None,
                resolution: None,
                truncated: false,
                functions: None,
            },
            sample_count: 10,
            service: None,
            interval_ns: iv,
        };
        let base = CorrelatedProfile {
            tree: ProfileTree {
                frames: vec![
                    ProfileFrame {
                        key: "f0".to_owned(),
                        name: "handle_req".to_owned(),
                        parent: None,
                        depth: 0,
                        self_weight: 20.0,
                        inclusive: 40.0,
                        baseline: None,
                    },
                    ProfileFrame {
                        key: "f1".to_owned(),
                        name: "old_helper".to_owned(),
                        parent: Some(0),
                        depth: 1,
                        self_weight: 20.0,
                        inclusive: 20.0,
                        baseline: None,
                    },
                ],
                unit: "nanoseconds".to_owned(),
                from_ns: None,
                to_ns: None,
                resolution: None,
                truncated: false,
                functions: None,
            },
            sample_count: 4,
            service: None,
            interval_ns: iv,
        };
        let diff = diff_correlated_profiles(&head, &base);
        assert_eq!(diff.tree.frames.len(), 2);
        assert_eq!(
            diff.tree.frames.first().and_then(|f| f.baseline),
            Some(40.0)
        );
        assert_eq!(
            diff.tree
                .frames
                .get(1)
                .map(|f| (f.name.as_str(), f.inclusive, f.baseline)),
            Some(("old_helper", 0.0, Some(20.0)))
        );
    }
}
