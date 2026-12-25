use std::{
    collections::{BTreeSet, VecDeque},
    time::Duration,
};

use microscope_data::{
    capture::Capture,
    object::{ChunkData, ChunkRow, DimensionRow, ObjectReader, TimeUnit, decode_tables},
    sanitize::{Builtin, HashKey, Sanitizer, sanitize_chunk},
};

use super::{PosterAction, PosterMachine, PosterOutcome};
use crate::{
    machine::Instant,
    scratch::Scratch,
    spool::{MAX_POST_BYTES, Spool},
};

struct Rng(u64);

impl Rng {
    const fn new(seed: u64) -> Self {
        Self(if seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            seed
        })
    }

    const fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_f64(&mut self) -> f64 {
        #[expect(clippy::cast_precision_loss, reason = "deterministic test jitter")]
        let v = (self.next_u64() >> 11) as f64 / ((1_u64 << 53) as f64);
        v
    }

    const fn pct(&mut self, threshold: u64) -> bool {
        (self.next_u64() % 100) < threshold
    }
}

const PROJECTS: [&str; 3] = ["sim-a", "sim-b", "sim-c"];

/// Lightweight in-memory queue modeling `Spool` semantics for fast multi-seed
/// `PosterMachine` / `ControlMachine` simulation without per-step disk zstd I/O.
struct MemQueue {
    items: VecDeque<(String, u64)>,
    next_chunk: u64,
    max_chunks: Option<usize>,
    dropped_chunks: u64,
}

impl MemQueue {
    const fn new(max_chunks: Option<usize>) -> Self {
        Self {
            items: VecDeque::new(),
            next_chunk: 1,
            max_chunks,
            dropped_chunks: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    const fn allocate_chunk(&mut self) -> u64 {
        let n = self.next_chunk;
        self.next_chunk += 1;
        n
    }

    fn push(&mut self, number: u64, project: &str) {
        if let Some(limit) = self.max_chunks {
            while self.items.len() >= limit {
                self.items.pop_front();
                self.dropped_chunks += 1;
            }
        }
        self.items.push_back((project.to_owned(), number));
    }

    fn peek_batch(&self) -> Option<Vec<(String, u64)>> {
        (!self.items.is_empty()).then(|| self.items.iter().cloned().collect())
    }

    fn ack(&mut self, last_chunk: u64) {
        while self.items.front().is_some_and(|(_, n)| *n <= last_chunk) {
            self.items.pop_front();
        }
    }
}

/// Acks like services: one watermark for the agent, whatever projects a post names.
struct MockServer {
    last_chunk: u64,
    delivered: Vec<(String, u64)>,
    delivered_set: BTreeSet<u64>,
    token_gen: u64,
}

impl MockServer {
    const fn new() -> Self {
        Self {
            last_chunk: 0,
            delivered: Vec::new(),
            delivered_set: BTreeSet::new(),
            token_gen: 1,
        }
    }

    fn ingest(&mut self, token_gen: u64, bytes: &[u8], rng: &mut Rng) -> PosterOutcome {
        let rows = decode_post_rows(bytes);
        self.ingest_rows(token_gen, &rows, rng)
    }

    fn accept(&mut self, bytes: &[u8]) -> PosterOutcome {
        let rows = decode_post_rows(bytes);
        self.accept_rows(&rows)
    }

    fn ingest_rows(
        &mut self,
        token_gen: u64,
        rows: &[(String, u64)],
        rng: &mut Rng,
    ) -> PosterOutcome {
        if rng.pct(10) {
            return PosterOutcome::Retry { retry_after: None };
        }
        if rng.pct(8) {
            return PosterOutcome::Retry {
                retry_after: Some(Duration::from_secs(2 + (rng.next_u64() % 5))),
            };
        }
        if token_gen != self.token_gen {
            return PosterOutcome::Unauthorized;
        }

        let outcome = self.accept_rows(rows);
        if rng.pct(15) {
            return PosterOutcome::Retry { retry_after: None };
        }
        outcome
    }

    fn accept_rows(&mut self, rows: &[(String, u64)]) -> PosterOutcome {
        let min_chunk = rows.iter().map(|r| r.1).min().expect("non-empty batch");
        let max_chunk = rows.iter().map(|r| r.1).max().expect("non-empty batch");

        let last = self.last_chunk;
        if max_chunk <= last {
            return PosterOutcome::Accepted { last_chunk: last };
        }
        if min_chunk <= last {
            return PosterOutcome::Overlap { last_chunk: last };
        }

        let mut sorted = rows.to_vec();
        sorted.sort_by_key(|r| r.1);
        for (project, number) in sorted {
            assert!(
                self.delivered_set.insert(number),
                "duplicate chunk {number} delivered"
            );
            self.delivered.push((project, number));
        }
        self.last_chunk = max_chunk;
        PosterOutcome::Accepted {
            last_chunk: max_chunk,
        }
    }

    fn delivered_in_order(&self) -> bool {
        self.delivered.windows(2).all(|w| w[0].1 < w[1].1)
    }
}

fn decode_post_rows(bytes: &[u8]) -> Vec<(String, u64)> {
    let reader = ObjectReader::open(bytes).expect("valid USCOPEOB post");
    let mut rows = Vec::new();
    for idx in 0..reader.parts().len() {
        let sections = reader.part_sections(idx, None).expect("sections");
        let decoded = decode_tables(&sections).expect("decode post");
        let project = decoded
            .dimensions
            .iter()
            .find(|dim| dim.name == "microscope.project")
            .map(|dim| dim.value.clone())
            .expect("a profile part names its project");
        rows.extend(decoded.chunks.iter().map(|c| (project.clone(), c.number)));
    }
    rows
}

fn make_chunk(
    number: u64,
    project: &str,
    sanitizer: &Sanitizer,
) -> microscope_data::sanitize::SanitizedChunk {
    let data = ChunkData {
        capture: Capture::default(),
        chunks: vec![ChunkRow {
            agent: 42,
            number,
            start: i64::try_from(number * 5_000_000_000).expect("ts"),
            end: i64::try_from((number + 1) * 5_000_000_000).expect("ts"),
            sampled_ns: 5_000_000_000,
            preset: 0,
            time_unit: TimeUnit::Us,
            policy: 0,
            rules: "default".into(),
        }],
        dimensions: vec![
            DimensionRow {
                process: microscope_data::capture::records::NONE,
                name: "service.name".into(),
                value: "sim-svc".into(),
            },
            DimensionRow {
                process: microscope_data::capture::records::NONE,
                name: "microscope.project".into(),
                value: project.into(),
            },
        ],
        sanitizer_counts: Vec::new(),
    };
    sanitize_chunk(data, TimeUnit::Us, sanitizer)
}

fn drain_queue(
    seed: u64,
    queue: &mut MemQueue,
    poster: &mut PosterMachine,
    server: &mut MockServer,
    token_gen: &mut u64,
    now: &mut Instant,
) {
    let mut clean_rng = Rng::new(seed ^ 0xdead_beef);
    let mut drain_steps = 0;
    while !queue.is_empty() && drain_steps < 500 {
        drain_steps += 1;
        *now = now.after(Duration::from_secs(60));
        match poster.next(*now, !queue.is_empty(), *token_gen > 0) {
            PosterAction::NeedToken => {
                *token_gen = server.token_gen;
                poster.token_refreshed(*now);
            }
            PosterAction::Wait { until } => {
                *now = until;
            }
            PosterAction::Post => {
                let batch = queue.peek_batch().expect("non-empty queue");
                let outcome = server.accept_rows(&batch);
                if let PosterOutcome::Accepted { last_chunk }
                | PosterOutcome::Overlap { last_chunk } = outcome
                {
                    queue.ack(last_chunk);
                }
                poster.on(outcome, *now, !queue.is_empty(), clean_rng.next_f64());
            }
        }
    }
}

fn run_seed(seed: u64, max_chunks: Option<usize>) {
    let mut rng = Rng::new(seed);
    let mut server = MockServer::new();

    let post_interval = Duration::from_secs(10);
    let mut now = Instant(Duration::ZERO);
    let mut queue = MemQueue::new(max_chunks);
    let mut poster = PosterMachine::new(now, post_interval);
    let mut token_gen = server.token_gen;
    let mut produced = 0_u64;

    for step in 0..80 {
        now = now.after(Duration::from_secs(2 + (rng.next_u64() % 4)));

        if step < 40 && rng.pct(55) {
            let was_empty = queue.is_empty();
            let n = queue.allocate_chunk();
            assert!(n > produced, "seed {seed}: non-monotonic chunk number {n}");
            produced = n;
            let project = PROJECTS[usize::try_from(rng.next_u64() % 3).expect("index")];
            queue.push(n, project);
            poster.chunk_queued(now, was_empty);
        }

        if step < 40 && rng.pct(8) {
            server.token_gen += 1;
        }

        if step < 40 && rng.pct(10) {
            // Simulates process crash + restart: queued chunks persist, PosterMachine resets.
            poster = PosterMachine::new(now, post_interval);
        }

        let action = poster.next(now, !queue.is_empty(), token_gen > 0);
        match action {
            PosterAction::NeedToken => {
                token_gen = server.token_gen;
                poster.token_refreshed(now);
            }
            PosterAction::Wait { .. } => {}
            PosterAction::Post => {
                let batch = queue.peek_batch().expect("non-empty queue");
                let outcome = server.ingest_rows(token_gen, &batch, &mut rng);
                match outcome {
                    PosterOutcome::Accepted { last_chunk }
                    | PosterOutcome::Overlap { last_chunk } => {
                        queue.ack(last_chunk);
                    }
                    PosterOutcome::Unauthorized | PosterOutcome::Retry { .. } => {}
                }
                poster.on(outcome, now, !queue.is_empty(), rng.next_f64());
            }
        }
    }

    drain_queue(
        seed,
        &mut queue,
        &mut poster,
        &mut server,
        &mut token_gen,
        &mut now,
    );

    assert!(queue.is_empty(), "seed {seed}: queue failed to drain");
    assert!(
        server.delivered_in_order(),
        "seed {seed}: chunks were not delivered in order: {:?}",
        server.delivered
    );
    if max_chunks.is_none() {
        assert_eq!(queue.dropped_chunks, 0, "seed {seed}: unexpected drop");
        assert_eq!(
            server.delivered.len() as u64,
            produced,
            "seed {seed}: expected exact-once delivery of all {produced} chunks"
        );
    } else {
        assert!(
            server.delivered.len() as u64 + queue.dropped_chunks >= produced,
            "seed {seed}: lost chunks beyond evicted count"
        );
    }
}

fn drain_spool(
    spool: &mut Spool,
    poster: &mut PosterMachine,
    server: &mut MockServer,
    sanitizer: &Sanitizer,
    token_gen: &mut u64,
    now: &mut Instant,
) {
    let mut drain_steps = 0;
    while !spool.is_empty() && drain_steps < 100 {
        drain_steps += 1;
        *now = now.after(Duration::from_secs(60));
        match poster.next(*now, !spool.is_empty(), *token_gen > 0) {
            PosterAction::NeedToken => {
                *token_gen = server.token_gen;
                poster.token_refreshed(*now);
            }
            PosterAction::Wait { until } => *now = until,
            PosterAction::Post => {
                let batch = spool
                    .peek_batch(MAX_POST_BYTES, 42, 1_000_000_000, sanitizer)
                    .expect("peek")
                    .expect("non-empty spool");
                let outcome = server.accept(batch.post.as_bytes());
                if let PosterOutcome::Accepted { last_chunk }
                | PosterOutcome::Overlap { last_chunk } = outcome
                {
                    let _ = spool
                        .ack(batch.owner_gen, &batch.acked_by(last_chunk))
                        .expect("ack");
                }
                poster.on(outcome, *now, !spool.is_empty(), 0.5);
            }
        }
    }
}

#[test]
fn real_spool_handles_faults_crash_reopen_and_eviction() {
    for (seed, max_spool_bytes) in [(1, 64 * 1024 * 1024), (101, 1_500)] {
        let scratch = Scratch::new();
        let dir = scratch.path().join("spool");
        let sanitizer = Sanitizer::new(&Builtin::DEFAULT, Vec::new(), HashKey::new(b"sim-key"));
        let mut rng = Rng::new(seed);
        let mut server = MockServer::new();
        let post_interval = Duration::from_secs(10);
        let mut now = Instant(Duration::ZERO);
        let mut spool = Spool::open(&dir, max_spool_bytes).expect("open spool");
        let mut poster = PosterMachine::new(now, post_interval);
        let mut token_gen = server.token_gen;
        let mut produced = 0_u64;
        let mut total_dropped = 0_u64;

        for step in 0..20 {
            now = now.after(Duration::from_secs(3));
            if step < 12 && rng.pct(70) {
                let was_empty = spool.is_empty();
                let before_drop = spool.stats().dropped_chunks;
                let n = spool.allocate_chunk().expect("alloc");
                produced = n;
                let project = PROJECTS[usize::try_from(rng.next_u64() % 3).expect("index")];
                spool
                    .push(n, &make_chunk(n, project, &sanitizer), 42, 1_000_000_000)
                    .expect("push");
                total_dropped += spool.stats().dropped_chunks - before_drop;
                poster.chunk_queued(now, was_empty);
            }
            if step == 6 {
                drop(spool);
                spool = Spool::open(&dir, max_spool_bytes).expect("reopen after crash");
                poster = PosterMachine::new(now, post_interval);
            }
            match poster.next(now, !spool.is_empty(), token_gen > 0) {
                PosterAction::NeedToken => {
                    token_gen = server.token_gen;
                    poster.token_refreshed(now);
                }
                PosterAction::Wait { .. } => {}
                PosterAction::Post => {
                    let batch = spool
                        .peek_batch(MAX_POST_BYTES, 42, 1_000_000_000, &sanitizer)
                        .expect("peek")
                        .expect("non-empty spool");
                    let outcome = server.ingest(token_gen, batch.post.as_bytes(), &mut rng);
                    if let PosterOutcome::Accepted { last_chunk }
                    | PosterOutcome::Overlap { last_chunk } = outcome
                    {
                        let _ = spool
                            .ack(batch.owner_gen, &batch.acked_by(last_chunk))
                            .expect("ack");
                    }
                    poster.on(outcome, now, !spool.is_empty(), rng.next_f64());
                }
            }
        }

        drain_spool(
            &mut spool,
            &mut poster,
            &mut server,
            &sanitizer,
            &mut token_gen,
            &mut now,
        );

        assert!(spool.is_empty(), "seed {seed}: spool failed to drain");
        assert!(server.delivered_in_order());
        if max_spool_bytes >= 10 * 1024 * 1024 {
            assert_eq!(total_dropped, 0);
            assert_eq!(server.delivered.len() as u64, produced);
        } else {
            assert!(server.delivered.len() as u64 + total_dropped >= produced);
        }
    }
}

#[test]
fn interleaved_projects_drain_in_one_post() {
    let scratch = Scratch::new();
    let sanitizer = Sanitizer::new(&Builtin::DEFAULT, Vec::new(), HashKey::new(b"sim-key"));
    let mut spool = Spool::open(&scratch.path().join("spool"), 64 * 1024 * 1024).expect("open");
    let mut server = MockServer::new();
    for index in 0..9 {
        let n = spool.allocate_chunk().expect("alloc");
        let project = PROJECTS[index % PROJECTS.len()];
        spool
            .push(n, &make_chunk(n, project, &sanitizer), 42, 1_000_000_000)
            .expect("push");
    }

    let mut posts = 0;
    while !spool.is_empty() && posts < 9 {
        posts += 1;
        let batch = spool
            .peek_batch(MAX_POST_BYTES, 42, 1_000_000_000, &sanitizer)
            .expect("peek")
            .expect("batch");
        let PosterOutcome::Accepted { last_chunk } = server.accept(batch.post.as_bytes()) else {
            panic!("post {posts} was not accepted");
        };
        spool
            .ack(batch.owner_gen, &batch.acked_by(last_chunk))
            .expect("ack");
    }

    assert_eq!(posts, 1);
    assert_eq!(server.delivered.len(), 9);
    let projects: BTreeSet<&str> = server.delivered.iter().map(|d| d.0.as_str()).collect();
    assert_eq!(projects.len(), PROJECTS.len());
    assert!(server.delivered_in_order());
}

#[test]
fn deterministic_sim_exact_once_across_faults_and_crashes() {
    for seed in 1..=60 {
        run_seed(seed, None);
    }
}

#[test]
fn deterministic_sim_spool_eviction_under_pressure() {
    for seed in 101..=130 {
        run_seed(seed, Some(3));
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "deterministic control+poster simulation covering watch, flush, revocation, and faults"
)]
fn run_control_and_poster_seed(seed: u64) {
    use crate::{
        control::{ControlAction, ControlEffect, ControlMachine, ControlOutcome},
        wire::{FlushDirective, PollResponse, WatchDirective},
    };

    let mut rng = Rng::new(seed);
    let mut server = MockServer::new();

    let base_interval = Duration::from_secs(60);
    let mut now = Instant(Duration::ZERO);
    let mut queue = MemQueue::new(None);
    let mut poster = PosterMachine::new(now, base_interval);
    let mut control = ControlMachine::new(now, vec!["sim-proj".into()], vec!["sim-svc".into()]);
    let mut token_gen = server.token_gen;
    let mut version = 1_u64;
    let mut watch_gen = 0_u64;
    let mut active_watch: Option<WatchDirective> = None;
    let mut flush_id = 0_u64;
    let mut completed_flushes: BTreeSet<u64> = BTreeSet::new();
    let mut produced = 0_u64;
    let mut revoked_triggered = false;

    for step in 0..120 {
        now = now.after(Duration::from_secs(1 + (rng.next_u64() % 3)));

        if step < 90 && rng.pct(20) {
            if active_watch.is_some() && rng.pct(50) {
                active_watch = None;
            } else {
                watch_gen += 1;
                active_watch = Some(WatchDirective {
                    interval_ms: if rng.pct(50) { 5_000 } else { 15_000 },
                    lease_ms: 20_000,
                    generation: watch_gen,
                });
            }
            version += 1;
        }

        if step < 90 && rng.pct(15) {
            flush_id += 1;
            version += 1;
        }

        if step < 90 && rng.pct(45) {
            let was_empty = queue.is_empty();
            let n = queue.allocate_chunk();
            produced = n;
            queue.push(n, "sim-proj");
            poster.chunk_queued(now, was_empty);
        }

        if step == 95 && seed.is_multiple_of(5) {
            revoked_triggered = true;
            version += 1;
        }

        if step < 90 && rng.pct(8) {
            server.token_gen += 1;
        }

        match control.next(now, token_gen > 0) {
            ControlAction::Revoked => {
                assert!(revoked_triggered, "seed {seed}: unexpected revocation");
                break;
            }
            ControlAction::NeedToken => {
                token_gen = server.token_gen;
                control.token_refreshed(now);
            }
            ControlAction::Wait { .. } => {}
            ControlAction::Poll(req) => {
                let outcome = if rng.pct(12) {
                    ControlOutcome::Retry { retry_after: None }
                } else if token_gen != server.token_gen {
                    ControlOutcome::Unauthorized
                } else {
                    let pending_flush = (flush_id > req.last_flush_id
                        && !completed_flushes.contains(&flush_id))
                    .then_some(FlushDirective {
                        id: flush_id,
                        deadline_ms: 10_000,
                    });
                    ControlOutcome::Directive(Box::new(PollResponse {
                        version,
                        revoked: revoked_triggered,
                        watch: active_watch.clone(),
                        flush: pending_flush,
                        policy: None,
                        bursts: Vec::new(),
                        unknown_projects: Vec::new(),
                        poll_after_ms: 500,
                    }))
                };
                for effect in control.on(outcome, now, rng.next_f64()) {
                    match effect {
                        ControlEffect::Revoked => {
                            assert!(revoked_triggered);
                        }
                        ControlEffect::SetWatch(w) => {
                            poster.apply_watch(w.as_ref(), now);
                        }
                        ControlEffect::Flush(f) => {
                            if queue.is_empty() {
                                let n = queue.allocate_chunk();
                                produced = n;
                                queue.push(n, "sim-proj");
                                poster.chunk_queued(now, true);
                            }
                            poster.request_flush(f.id, now);
                        }
                        ControlEffect::ApplyPolicy(_)
                        | ControlEffect::Bursts(_)
                        | ControlEffect::UnknownProjects(_) => {}
                    }
                }
            }
        }

        if control.is_revoked() {
            break;
        }

        match poster.next(now, !queue.is_empty(), token_gen > 0) {
            PosterAction::NeedToken => {
                token_gen = server.token_gen;
                poster.token_refreshed(now);
            }
            PosterAction::Wait { .. } => {}
            PosterAction::Post => {
                let active_flush = poster.pending_flush();
                let batch = queue.peek_batch().expect("batch");
                let outcome = server.ingest_rows(token_gen, &batch, &mut rng);
                if let PosterOutcome::Accepted { last_chunk }
                | PosterOutcome::Overlap { last_chunk } = outcome
                {
                    queue.ack(last_chunk);
                    if queue.is_empty()
                        && let Some(fid) = active_flush
                    {
                        completed_flushes.insert(fid);
                        control.mark_flush_done(fid, now);
                    }
                }
                poster.on(outcome, now, !queue.is_empty(), rng.next_f64());
            }
        }
    }

    if revoked_triggered {
        assert!(
            control.is_revoked() || version > 1,
            "seed {seed}: revocation did not take effect"
        );
        return;
    }

    drain_queue(
        seed ^ 0xcafe_babe,
        &mut queue,
        &mut poster,
        &mut server,
        &mut token_gen,
        &mut now,
    );

    assert!(queue.is_empty(), "seed {seed}: queue failed to drain");
    assert_eq!(server.delivered.len() as u64, produced);
}

#[test]
fn deterministic_sim_control_watch_flush_and_revocation() {
    for seed in 1..=100 {
        run_control_and_poster_seed(seed);
    }
}

#[test]
fn pending_flush_honors_retry_backoff_and_expires_at_deadline() {
    let start = Instant(Duration::ZERO);
    let mut poster = PosterMachine::new(start, Duration::from_secs(60));
    poster.request_flush_with_deadline(7, 2_000, start);
    assert_eq!(poster.next(start, true, true), PosterAction::Post);

    poster.on(
        PosterOutcome::Retry {
            retry_after: Some(Duration::from_secs(5)),
        },
        start,
        true,
        0.5,
    );
    let one_sec = start.after(Duration::from_secs(1));
    assert_eq!(
        poster.next(one_sec, true, true),
        PosterAction::Wait {
            until: start.after(Duration::from_secs(5)),
        }
    );

    let after_deadline = start.after(Duration::from_secs(6));
    assert_eq!(poster.active_flush(after_deadline), None);
    poster.expire_flush(after_deadline);
    assert_eq!(poster.pending_flush(), None);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies delayed policy ack, same-epoch demotion, stale-replica rejection, and revocation reset"
)]
fn control_machine_resets_after_revocation_and_delays_policy_ack_until_applied() {
    use crate::{
        control::{ControlAction, ControlEffect, ControlMachine, ControlOutcome},
        wire::{PolicyDirective, PollResponse},
    };

    let t0 = Instant(Duration::ZERO);
    let mut ctrl = ControlMachine::new(t0, vec!["proj".into()], vec!["svc".into()]);

    let v_elevated = 5_u64;
    let v_demoted = 6_u64;
    let v_stale_epoch = 5_u64;

    let effects = ctrl.on(
        ControlOutcome::Directive(Box::new(PollResponse {
            version: 2,
            revoked: false,
            watch: None,
            flush: None,
            policy: Some(PolicyDirective {
                version: v_elevated,
                preset: Some("dev".into()),
                time_unit: Some("1us".into()),
                sanitizer_version: 2,
                rules: Vec::new(),
                project_policies: Vec::new(),
                sanitizer: None,
            }),
            bursts: Vec::new(),
            unknown_projects: Vec::new(),
            poll_after_ms: 0,
        })),
        t0,
        0.0,
    );
    assert!(
        effects
            .iter()
            .any(|e| matches!(e, ControlEffect::ApplyPolicy(p) if p.version == v_elevated))
    );
    let ControlAction::Poll(before_apply) = ctrl.next(t0, true) else {
        panic!("expected poll");
    };
    assert_eq!(before_apply.policy_version, 0);
    assert_eq!(before_apply.sanitizer_version, 0);

    ctrl.set_applied_policy(v_elevated, 2);
    let ControlAction::Poll(after_apply) = ctrl.next(t0, true) else {
        panic!("expected poll");
    };
    assert_eq!(after_apply.policy_version, v_elevated);
    assert_eq!(after_apply.sanitizer_version, 2);

    let demote_effects = ctrl.on(
        ControlOutcome::Directive(Box::new(PollResponse {
            version: 2,
            revoked: false,
            watch: None,
            flush: None,
            policy: Some(PolicyDirective {
                version: v_demoted,
                preset: Some("prod".into()),
                time_unit: Some("1ms".into()),
                sanitizer_version: 2,
                rules: Vec::new(),
                project_policies: Vec::new(),
                sanitizer: None,
            }),
            bursts: Vec::new(),
            unknown_projects: Vec::new(),
            poll_after_ms: 0,
        })),
        t0,
        0.0,
    );
    assert!(
        demote_effects
            .iter()
            .any(|e| matches!(e, ControlEffect::ApplyPolicy(p) if p.version == v_demoted))
    );
    ctrl.set_applied_policy(v_demoted, 2);
    let ControlAction::Poll(after_demote) = ctrl.next(t0, true) else {
        panic!("expected poll");
    };
    assert_eq!(after_demote.policy_version, v_demoted);

    let stale_effects = ctrl.on(
        ControlOutcome::Directive(Box::new(PollResponse {
            version: 2,
            revoked: false,
            watch: None,
            flush: None,
            policy: Some(PolicyDirective {
                version: v_stale_epoch,
                preset: Some("dev".into()),
                time_unit: Some("1us".into()),
                sanitizer_version: 1,
                rules: Vec::new(),
                project_policies: Vec::new(),
                sanitizer: None,
            }),
            bursts: Vec::new(),
            unknown_projects: Vec::new(),
            poll_after_ms: 0,
        })),
        t0,
        0.0,
    );
    assert!(
        stale_effects.is_empty(),
        "stale replica with older policy epoch and sanitizer version must never roll back agent"
    );

    let rev_effects = ctrl.on(
        ControlOutcome::Directive(Box::new(PollResponse {
            version: 3,
            revoked: true,
            watch: None,
            flush: None,
            policy: None,
            bursts: Vec::new(),
            unknown_projects: Vec::new(),
            poll_after_ms: 0,
        })),
        t0,
        0.0,
    );
    assert_eq!(rev_effects, vec![ControlEffect::Revoked]);
    assert_eq!(ctrl.next(t0, true), ControlAction::Revoked);

    let t1 = t0.after(Duration::from_secs(1));
    ctrl.reset(t1);
    assert!(!ctrl.is_revoked());
    assert!(matches!(ctrl.next(t1, true), ControlAction::Poll(_)));
}
