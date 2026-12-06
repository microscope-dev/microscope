//! Deterministic simulation testing (DST) for the profiler recording pipeline.
//!
//! Exercises the real `record::Processor`, `Cut` (whole, rolling window, segments),
//! `budget::Model`, `ladder::Ladder`, and `Profile` serialization/merging under a
//! deterministic virtual clock and simulated perf ring backpressure—zero sleeps,
//! zero real kernel perf events, bit-for-bit reproducible from a `u64` seed.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::too_many_lines
)]

use std::collections::BTreeSet;
use std::time::Duration;

use crate::backend::perf::{self, decode};
use crate::capture::records::GapReason;
use crate::debug_info::DebugFileSearch;
use crate::model::{Pid, Tid};
use crate::profiler::budget::{Budget, FEWEST_SHARE, Model, Observation};
use crate::profiler::ladder::{HOLD, Ladder, Move, Period, Rung};
use crate::profiler::record::Processor;
use crate::profiler::{Cuts, Profile};

/// Deterministic `SplitMix64` PRNG so every simulation seed replays bit-for-bit.
#[derive(Debug, Clone)]
struct Rng(u64);

impl Rng {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    const fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    const fn range(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            return lo;
        }
        lo + (self.next_u64() % (hi - lo))
    }

    const fn chance(&mut self, num: u64, den: u64) -> bool {
        self.range(0, den) < num
    }
}

/// Monotonic virtual clock in nanoseconds.
#[derive(Debug, Clone)]
struct SimClock {
    now_ns: u64,
}

impl SimClock {
    const fn new(start_ns: u64) -> Self {
        Self { now_ns: start_ns }
    }

    const fn now(&self) -> u64 {
        self.now_ns
    }

    const fn advance(&mut self, delta_ns: u64) -> u64 {
        self.now_ns = self.now_ns.saturating_add(delta_ns);
        self.now_ns
    }
}

/// Simulated perf ring + backpressure state machine.
///
/// Tracks queued ring bytes, transitions through normal -> shortened stacks ->
/// paused (`GapReason::Behind`), and accounts every emitted sample or drop.
struct SimRing {
    capacity_bytes: usize,
    short_threshold: usize,
    queued_bytes: usize,
    paused_since: Option<u64>,
    counts: perf::Counts,
    emitted_samples: u64,
    dropped_samples: u64,
}

impl SimRing {
    const fn new(capacity_bytes: usize) -> Self {
        Self {
            capacity_bytes,
            short_threshold: capacity_bytes / 2,
            queued_bytes: 0,
            paused_since: None,
            counts: perf::Counts {
                counted: 0,
                lost_samples: 0,
                lost_records: 0,
                untrusted: 0,
                shortened: 0,
            },
            emitted_samples: 0,
            dropped_samples: 0,
        }
    }

    fn emit_sample(
        &mut self,
        now: u64,
        pid: Pid,
        tid: Tid,
        period: u64,
        ip: u64,
        processor: &mut Processor,
    ) {
        self.counts.counted += period;
        if self.paused_since.is_some() {
            return;
        }

        let sample_bytes = if self.queued_bytes >= self.short_threshold {
            self.counts.shortened += 1;
            256
        } else {
            2048
        };

        if self.queued_bytes + sample_bytes > self.capacity_bytes {
            // Ring saturated: pause sampling and open a Behind gap.
            self.paused_since = Some(now);
            self.counts.lost_samples += 1;
            self.dropped_samples += 1;
            processor.process(decode::Record::Lost {
                count: 1,
                time: now,
            });
            return;
        }

        self.queued_bytes += sample_bytes;
        self.emitted_samples += 1;
        let chain_bytes = ip.to_le_bytes();
        let sample = decode::Sample {
            identifier: 1,
            pid,
            tid,
            time: now,
            cpu: 0,
            period,
            kernel: false,
            exact_ip: true,
            chain: decode::Words::new(&chain_bytes),
            registers: decode::Words::new(&[]),
            stack: &[],
            stack_asked: if sample_bytes == 256 { 256 } else { 2048 },
            ibs_stall_cycles: None,
        };
        processor.process(decode::Record::Sample(sample));
    }

    fn drain(&mut self, bytes: usize, now: u64, processor: &mut Processor) {
        self.queued_bytes = self.queued_bytes.saturating_sub(bytes);
        if self.queued_bytes < self.short_threshold / 2
            && let Some(start) = self.paused_since.take()
            && now > start
        {
            processor.gap(start, now, GapReason::Behind);
        }
    }

    fn finish_gaps(&mut self, now: u64, processor: &mut Processor) {
        if let Some(start) = self.paused_since.take()
            && now > start
        {
            processor.gap(start, now, GapReason::Behind);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RunDigest {
    segments: usize,
    total_samples: usize,
    total_counted: u64,
    total_lost: u64,
    total_off_cpu: u64,
    final_share_bps: u64,
}

fn run_segmented_sim(seed: u64) -> RunDigest {
    let mut rng = Rng::new(seed);
    let mut clock = SimClock::new(10_000_000);
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    let seg_ns = rng.range(10_000_000, 40_000_000);
    processor.cuts(Cuts::Segments(Duration::from_nanos(seg_ns)));

    let pid = Pid::new(42_000 + u32::try_from(seed % 1000).unwrap_or(0));
    let main_tid = pid.leader();
    let worker_tid = Tid::new(pid.get() + 1);

    let t0 = clock.now();
    processor.process(decode::Record::Comm {
        pid,
        tid: main_tid,
        name: b"sim-worker",
        exec: true,
        time: t0,
    });
    processor.process(decode::Record::Fork {
        pid,
        ppid: Pid::new(1),
        tid: worker_tid,
        ptid: main_tid,
        time: t0,
    });
    processor.observe(t0, perf::Counts::default());

    let mut sim_ring = SimRing::new(16 * 1024);
    let mut worker_sleeping = false;
    let mut segments: Vec<Profile> = Vec::new();
    let mut next_cut = t0 + seg_ns;

    let steps = rng.range(80, 180);
    for _ in 0..steps {
        let dt = rng.range(200_000, 2_500_000);
        let now = clock.advance(dt);
        let tid = if rng.chance(1, 3) && !worker_sleeping {
            worker_tid
        } else {
            main_tid
        };
        let ip = 0x0040_1000 + (rng.range(0, 8) * 16);
        sim_ring.emit_sample(now, pid, tid, 1_000_000, ip, &mut processor);

        if rng.chance(1, 7) {
            worker_sleeping = !worker_sleeping;
            processor.process(decode::Record::Switch {
                pid,
                tid: worker_tid,
                out: worker_sleeping,
                preempted: rng.chance(1, 4),
                time: now,
            });
        }

        if rng.chance(2, 3) {
            let drain = usize::try_from(rng.range(1024, 6144)).unwrap_or(2048);
            sim_ring.drain(drain, now, &mut processor);
        }

        if rng.chance(1, 4) {
            processor.observe(now, sim_ring.counts);
        }

        if now >= next_cut {
            processor.observe(now, sim_ring.counts);
            // Advance once more so the observed mark ripens before save().
            let ripe = clock.advance(100_000);
            sim_ring.emit_sample(ripe, pid, main_tid, 1_000_000, 0x0040_1000, &mut processor);
            if let Some(capture) = processor.save() {
                capture.validate().expect("segment capture must validate");
                segments.push(Profile::from_capture(capture));
            }
            next_cut = ripe + seg_ns;
        }
    }

    let end = clock.advance(1_000_000);
    if worker_sleeping {
        processor.process(decode::Record::Switch {
            pid,
            tid: worker_tid,
            out: false,
            preempted: false,
            time: end,
        });
    }
    sim_ring.finish_gaps(end, &mut processor);
    processor.observe(end, sim_ring.counts);
    let final_cap = processor.finish();
    final_cap.validate().expect("final capture must validate");
    segments.push(Profile::from_capture(final_cap));

    // Invariant: segments tile seamlessly with zero overlaps or gaps between boundaries.
    let mut prev_end: Option<i64> = None;
    let mut total_samples = 0usize;
    let mut total_counted = 0u64;
    let mut total_lost = 0u64;
    let mut total_off_cpu = 0u64;
    let mut seen_times: BTreeSet<i64> = BTreeSet::new();

    for (idx, seg) in segments.iter().enumerate() {
        let (start, seg_end) = seg.span();
        assert!(
            start <= seg_end,
            "seed {seed:#x} seg {idx}: {start}..{seg_end}"
        );
        if let Some(prev) = prev_end {
            assert_eq!(
                prev, start,
                "seed {seed:#x} seg {idx} does not tile previous end {prev} vs {start}"
            );
        }
        prev_end = Some(seg_end);

        let is_last = idx + 1 == segments.len();
        for stack in seg.stacks() {
            assert!(
                stack.time >= start && (stack.time < seg_end || (is_last && stack.time <= seg_end)),
                "seed {seed:#x} seg {idx}: stack time {} outside {start}..{seg_end}",
                stack.time
            );
            assert!(
                seen_times.insert(stack.time),
                "seed {seed:#x} seg {idx}: duplicate sample timestamp {} across segments",
                stack.time
            );
        }

        total_samples += seg.samples();
        total_counted += seg.counted();
        total_lost += seg.lost_samples();
        total_off_cpu += seg.off_cpu().iter().map(|i| i.duration).sum::<u64>();
    }

    assert_eq!(
        u64::try_from(total_samples).unwrap_or(0),
        sim_ring.emitted_samples,
        "seed {seed:#x}: sample count conservation violated"
    );
    assert_eq!(
        total_counted, sim_ring.counts.counted,
        "seed {seed:#x}: counted CPU conservation violated"
    );
    assert_eq!(
        total_lost, sim_ring.dropped_samples,
        "seed {seed:#x}: lost sample accounting violated"
    );

    // Exercise budget::Model + ladder::Ladder under the same PRNG stream.
    let budget = Budget::PRODUCTION;
    let mut model = Model::new(budget, Some(99), 4);
    let mut ladder = Ladder::new([Rung::Stacks, Rung::Strings, Rung::Sampled]);
    let mut pacing_now = 0_u64;
    for epoch in 0..40 {
        pacing_now += u64::try_from(budget.period.as_nanos()).unwrap_or(1_000_000_000);
        let spike = epoch < 15 && rng.chance(3, 4);
        let cpu_ms = if spike {
            rng.range(40, 120)
        } else {
            rng.range(1, 6)
        };
        let share = model.step(
            budget,
            Observation {
                period: budget.period,
                cpu: Duration::from_millis(cpu_ms),
                processing: Duration::from_millis(cpu_ms / 2),
                raised: 1000,
                kept: (1000.0 * model.share()).max(1.0) as u64,
            },
        );
        assert!(
            (FEWEST_SHARE..=1.0).contains(&share),
            "seed {seed:#x}: share {share} out of bounds"
        );
        let over = cpu_ms > 20;
        let used = cpu_ms as f64 / 1000.0;
        let _ = ladder.judge(
            Period {
                over,
                used,
                calls: 500.0,
            },
            pacing_now,
        );
    }

    RunDigest {
        segments: segments.len(),
        total_samples,
        total_counted,
        total_lost,
        total_off_cpu,
        final_share_bps: (model.share() * 10_000.0) as u64,
    }
}

#[test]
fn profiler_dst_segmented_invariants_hold_across_100_seeds() {
    for seed in 0..100_u64 {
        let digest = run_segmented_sim(seed.wrapping_mul(0x517c_c1b7_2722_0a95) ^ 0xdead_beef);
        assert!(
            digest.segments >= 2,
            "seed {seed}: expected multiple segments"
        );
        assert!(digest.total_samples > 0, "seed {seed}: expected samples");
    }
}

#[test]
fn profiler_dst_is_bit_for_bit_deterministic() {
    for seed in [1_u64, 42, 0xcafe_babe, 0x1234_5678_9abc_def0] {
        let first = run_segmented_sim(seed);
        let second = run_segmented_sim(seed);
        assert_eq!(first, second, "seed {seed:#x} was not deterministic");
    }
}

#[test]
fn profiler_dst_rolling_window_trims_old_phase_and_preserves_trigger_save() {
    let mut clock = SimClock::new(1_000_000_000);
    let window_ns = 100_000_000_u64;
    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    processor.cuts(Cuts::Window(Duration::from_nanos(window_ns)));

    let pid = Pid::new(7777);
    let tid = pid.leader();
    let t0 = clock.now();
    processor.process(decode::Record::Comm {
        pid,
        tid,
        name: b"window-sim",
        exec: true,
        time: t0,
    });
    processor.observe(t0, perf::Counts::default());

    let mut counts = perf::Counts::default();
    let emit = |processor: &mut Processor, counts: &mut perf::Counts, time: u64, ip: u64| {
        counts.counted += 1_000_000;
        let chain_bytes = ip.to_le_bytes();
        processor.process(decode::Record::Sample(decode::Sample {
            identifier: 1,
            pid,
            tid,
            time,
            cpu: 0,
            period: 1_000_000,
            kernel: false,
            exact_ip: true,
            chain: decode::Words::new(&chain_bytes),
            registers: decode::Words::new(&[]),
            stack: &[],
            stack_asked: 512,
            ibs_stall_cycles: None,
        }));
    };

    // Phase 1: 60ms at IP 0x1111_0000
    for _ in 0..30 {
        let now = clock.advance(2_000_000);
        emit(&mut processor, &mut counts, now, 0x1111_0000);
    }
    let trigger_at = clock.advance(1_000_000);
    processor.observe(trigger_at, counts);
    let ripe1 = clock.advance(1_000_000);
    emit(&mut processor, &mut counts, ripe1, 0x1111_0000);

    let saved = Profile::from_capture(processor.save().expect("window save during phase 1"));
    saved.capture().validate().expect("saved window validates");
    assert!(saved.samples() >= 30, "saved {} samples", saved.samples());

    // Phase 2: 250ms (> 2x window) at IP 0x2222_0000 with periodic observations so phase 1 ages out.
    let phase2_start = clock.now();
    for i in 0..125 {
        let now = clock.advance(2_000_000);
        emit(&mut processor, &mut counts, now, 0x2222_0000);
        if i % 10 == 0 {
            processor.observe(now, counts);
        }
    }
    let end = clock.advance(1_000_000);
    processor.observe(end, counts);
    let final_profile = Profile::from_capture(processor.finish());
    final_profile
        .capture()
        .validate()
        .expect("final window validates");

    let (start, span_end) = final_profile.span();
    let span = u64::try_from(span_end - start).expect("ordered span");
    assert!(
        span >= window_ns,
        "span {span} shorter than window {window_ns}"
    );
    assert!(
        start >= i64::try_from(phase2_start).expect("fits i64"),
        "phase 1 was not trimmed: start={start}, phase2_start={phase2_start}"
    );
    assert!(
        final_profile.stacks().iter().all(|s| s.time >= start),
        "retained stack predates window start"
    );
    assert!(
        final_profile.counted() > 0 && final_profile.counted() <= span + 2_000_000,
        "counted {} exceeded window span {}",
        final_profile.counted(),
        span
    );
}

#[test]
fn profiler_dst_budget_and_ladder_shed_under_load_and_recover() {
    let budget = Budget::PRODUCTION;
    let mut model = Model::new(budget, Some(99), 8);
    let mut ladder = Ladder::new([Rung::Stacks, Rung::Strings, Rung::Sampled]);

    let initial_share = model.share();
    let mut now = 0_u64;
    let step_ns = u64::try_from(HOLD.as_nanos()).unwrap_or(5_000_000_000) + 1;

    // Sustained overload: 5x CPU budget -> share drops and ladder sheds rungs.
    let mut shed_moves = 0usize;
    for _ in 0..6 {
        now += step_ns;
        let share = model.step(
            budget,
            Observation {
                period: budget.period,
                cpu: Duration::from_millis(80),
                processing: Duration::from_millis(60),
                raised: 1000,
                kept: (1000.0 * model.share()).max(1.0) as u64,
            },
        );
        assert!(share <= initial_share);
        if matches!(
            ladder.judge(
                Period {
                    over: true,
                    used: 0.08,
                    calls: 10_000.0,
                },
                now,
            ),
            Some(Move::Down(_))
        ) {
            shed_moves += 1;
        }
    }
    assert!(shed_moves >= 1, "ladder must shed under sustained overload");
    assert!(
        model.share() < initial_share,
        "budget model must reduce share under sustained overload"
    );

    // Load subsides: ladder restores rungs cleanly after HOLD intervals.
    let mut restored = 0usize;
    for _ in 0..8 {
        now += step_ns;
        model.step(
            budget,
            Observation {
                period: budget.period,
                cpu: Duration::from_micros(200),
                processing: Duration::from_micros(100),
                raised: 1000,
                kept: (1000.0 * model.share()).max(1.0) as u64,
            },
        );
        if matches!(
            ladder.judge(
                Period {
                    over: false,
                    used: 0.0002,
                    calls: 50.0,
                },
                now,
            ),
            Some(Move::Up(_))
        ) {
            restored += 1;
        }
    }
    assert!(
        restored >= 1,
        "ladder must restore rungs once load subsides"
    );
}
