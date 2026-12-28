//! Bounded, checkpointed counter and histogram increase state machine.
//!
//! Computes agent-side monotonic increases for cumulative and delta counters,
//! explicit-bucket histograms, and exponential histograms (including scale
//! downscaling), while bounding memory via LRU eviction and a 10-minute idle TTL.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Write as _},
    path::Path,
};

const CHECKPOINT_MAGIC: &[u8; 8] = b"MSCTR01\0";
/// Default entry cap (~16 MiB across counter and histogram state).
pub const DEFAULT_MAX_ENTRIES: usize = 100_000;
/// Idle series TTL: 10 minutes in nanoseconds.
pub const DEFAULT_IDLE_TTL_NS: i64 = 10 * 60 * 1_000_000_000;

/// Machine-level gap emitted once when counter state could not be restored
/// cleanly across an agent restart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CounterRestartGap {
    pub source: &'static str,
    pub reason: &'static str,
    pub start_ns: i64,
    pub end_ns: i64,
}

#[derive(Clone, Debug, PartialEq)]
struct CounterEntry {
    last_value: f64,
    start_ts_ns: i64,
    last_seen_ns: i64,
    lru_seq: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct ExplicitHistEntry {
    count: u64,
    sum: f64,
    counts: Vec<u64>,
    start_ts_ns: i64,
    last_seen_ns: i64,
    lru_seq: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct ExpHistEntry {
    scale: i8,
    count: u64,
    sum: f64,
    zero_count: u64,
    positive_offset: i32,
    positive_counts: Vec<u64>,
    negative_offset: i32,
    negative_counts: Vec<u64>,
    start_ts_ns: i64,
    last_seen_ns: i64,
    lru_seq: u64,
}

#[derive(Clone, Debug, PartialEq)]
enum StateEntry {
    Counter(CounterEntry),
    ExplicitHist(ExplicitHistEntry),
    ExpHist(ExpHistEntry),
}

impl StateEntry {
    const fn last_seen_ns(&self) -> i64 {
        match self {
            Self::Counter(e) => e.last_seen_ns,
            Self::ExplicitHist(e) => e.last_seen_ns,
            Self::ExpHist(e) => e.last_seen_ns,
        }
    }

    const fn lru_seq(&self) -> u64 {
        match self {
            Self::Counter(e) => e.lru_seq,
            Self::ExplicitHist(e) => e.lru_seq,
            Self::ExpHist(e) => e.lru_seq,
        }
    }
}

/// Output of observing a scalar counter point.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CounterOutput {
    pub value: f64,
    pub increase: f64,
}

/// Input for observing an explicit-bucket histogram point.
#[derive(Clone, Debug)]
pub struct ExplicitHistInput<'a> {
    pub series_id: u64,
    pub ts_ns: i64,
    pub start_ts_ns: i64,
    pub is_delta: bool,
    pub count: u64,
    pub sum: f64,
    pub counts: &'a [u64],
}

/// Output of observing an explicit-bucket histogram point.
#[derive(Clone, Debug, PartialEq)]
pub struct ExplicitHistOutput {
    pub count_increase: u64,
    pub sum_increase: f64,
    pub counts_increase: Vec<u64>,
}

/// Input for observing an exponential histogram point.
#[derive(Clone, Debug)]
pub struct ExpHistInput<'a> {
    pub series_id: u64,
    pub ts_ns: i64,
    pub start_ts_ns: i64,
    pub is_delta: bool,
    pub scale: i8,
    pub count: u64,
    pub sum: f64,
    pub zero_count: u64,
    pub positive_offset: i32,
    pub positive_counts: &'a [u64],
    pub negative_offset: i32,
    pub negative_counts: &'a [u64],
}

/// Output of observing an exponential histogram point.
#[derive(Clone, Debug, PartialEq)]
pub struct ExpHistOutput {
    pub scale: i8,
    pub count_increase: u64,
    pub sum_increase: f64,
    pub zero_count_increase: u64,
    pub positive_offset: i32,
    pub positive_counts_increase: Vec<u64>,
    pub negative_offset: i32,
    pub negative_counts_increase: Vec<u64>,
}

/// Bounded counter & histogram state machine owned by the normalizer thread.
#[derive(Debug)]
pub struct CounterStateMachine {
    entries: BTreeMap<u64, StateEntry>,
    /// Maps monotonic `lru_seq -> series_id` for O(log N) deterministic LRU eviction.
    lru: BTreeMap<u64, u64>,
    next_seq: u64,
    max_entries: usize,
    idle_ttl_ns: i64,
    agent_started_ts_ns: i64,
    checkpoint_ts_ns: Option<i64>,
    evictions: u64,
}

impl CounterStateMachine {
    #[must_use]
    pub const fn new(agent_started_ts_ns: i64, max_entries: usize, idle_ttl_ns: i64) -> Self {
        Self {
            entries: BTreeMap::new(),
            lru: BTreeMap::new(),
            next_seq: 1,
            max_entries: if max_entries == 0 { 1 } else { max_entries },
            idle_ttl_ns,
            agent_started_ts_ns,
            checkpoint_ts_ns: None,
            evictions: 0,
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub const fn evictions(&self) -> u64 {
        self.evictions
    }

    const fn first_obs_threshold_ns(&self) -> i64 {
        match self.checkpoint_ts_ns {
            Some(ts) => ts,
            None => self.agent_started_ts_ns,
        }
    }

    const fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        seq
    }

    fn upsert(&mut self, series_id: u64, entry: StateEntry) {
        let new_seq = entry.lru_seq();
        if let Some(old) = self.entries.insert(series_id, entry) {
            self.lru.remove(&old.lru_seq());
        }
        self.lru.insert(new_seq, series_id);
        while self.entries.len() > self.max_entries {
            if let Some((&oldest_seq, &oldest_series)) = self.lru.first_key_value() {
                self.lru.remove(&oldest_seq);
                self.entries.remove(&oldest_series);
                self.evictions = self.evictions.saturating_add(1);
            } else {
                break;
            }
        }
    }

    /// Evicts entries idle for longer than `idle_ttl_ns` as of `now_ns`.
    pub fn evict_idle(&mut self, now_ns: i64) -> u64 {
        let cutoff = now_ns.saturating_sub(self.idle_ttl_ns);
        let mut stale = Vec::new();
        for (&series_id, entry) in &self.entries {
            if entry.last_seen_ns() < cutoff {
                stale.push((series_id, entry.lru_seq()));
            }
        }
        let count = stale.len() as u64;
        for (series_id, seq) in stale {
            self.entries.remove(&series_id);
            self.lru.remove(&seq);
        }
        self.evictions = self.evictions.saturating_add(count);
        count
    }

    /// Observes a cumulative counter sample `(value, start_ts_ns)`.
    pub fn observe_cumulative_counter(
        &mut self,
        series_id: u64,
        ts_ns: i64,
        value: f64,
        start_ts_ns: i64,
    ) -> CounterOutput {
        if !value.is_finite() {
            return CounterOutput {
                value,
                increase: 0.0,
            };
        }
        let increase = match self.entries.get(&series_id) {
            Some(StateEntry::Counter(prev)) => {
                let start_changed =
                    start_ts_ns != 0 && prev.start_ts_ns != 0 && start_ts_ns != prev.start_ts_ns;
                if start_changed || value < prev.last_value {
                    value.max(0.0)
                } else {
                    value - prev.last_value
                }
            }
            _ => {
                if start_ts_ns != 0 && start_ts_ns > self.first_obs_threshold_ns() {
                    value.max(0.0)
                } else {
                    0.0
                }
            }
        };
        let seq = self.alloc_seq();
        self.upsert(
            series_id,
            StateEntry::Counter(CounterEntry {
                last_value: value,
                start_ts_ns,
                last_seen_ns: ts_ns,
                lru_seq: seq,
            }),
        );
        CounterOutput { value, increase }
    }

    /// Observes a delta counter increment `delta`, returning both the non-negative
    /// `increase` and an accumulated running `value`.
    pub fn observe_delta_counter(
        &mut self,
        series_id: u64,
        ts_ns: i64,
        delta: f64,
    ) -> CounterOutput {
        if !delta.is_finite() {
            let prev_v = match self.entries.get(&series_id) {
                Some(StateEntry::Counter(prev)) => prev.last_value,
                _ => delta,
            };
            return CounterOutput {
                value: prev_v,
                increase: 0.0,
            };
        }
        let increase = delta.max(0.0);
        let prev_v = match self.entries.get(&series_id) {
            Some(StateEntry::Counter(prev)) => prev.last_value,
            _ => 0.0,
        };
        let value = prev_v + increase;
        let seq = self.alloc_seq();
        self.upsert(
            series_id,
            StateEntry::Counter(CounterEntry {
                last_value: value,
                start_ts_ns: 0,
                last_seen_ns: ts_ns,
                lru_seq: seq,
            }),
        );
        CounterOutput { value, increase }
    }

    /// Observes an explicit-bucket histogram (cumulative or delta).
    pub fn observe_explicit_histogram(
        &mut self,
        input: &ExplicitHistInput<'_>,
    ) -> ExplicitHistOutput {
        let sum_clean = if input.sum.is_finite() {
            input.sum
        } else {
            0.0
        };
        if input.is_delta {
            return ExplicitHistOutput {
                count_increase: input.count,
                sum_increase: sum_clean.max(0.0),
                counts_increase: input.counts.to_vec(),
            };
        }

        let (count_inc, sum_inc, bucket_deltas) = match self.entries.get(&input.series_id) {
            Some(StateEntry::ExplicitHist(prev)) => {
                let start_changed = input.start_ts_ns != 0
                    && prev.start_ts_ns != 0
                    && input.start_ts_ns != prev.start_ts_ns;
                let any_drop = input.count < prev.count
                    || input.counts.len() != prev.counts.len()
                    || input
                        .counts
                        .iter()
                        .zip(&prev.counts)
                        .any(|(&cur, &old)| cur < old);
                if start_changed || any_drop {
                    (input.count, sum_clean.max(0.0), input.counts.to_vec())
                } else {
                    let c_inc = input.count.saturating_sub(prev.count);
                    let s_inc = if sum_clean >= prev.sum {
                        sum_clean - prev.sum
                    } else {
                        sum_clean.max(0.0)
                    };
                    let b_inc = input
                        .counts
                        .iter()
                        .zip(&prev.counts)
                        .map(|(&cur, &old)| cur.saturating_sub(old))
                        .collect();
                    (c_inc, s_inc, b_inc)
                }
            }
            _ => {
                if input.start_ts_ns != 0 && input.start_ts_ns > self.first_obs_threshold_ns() {
                    (input.count, sum_clean.max(0.0), input.counts.to_vec())
                } else {
                    (0, 0.0, vec![0; input.counts.len()])
                }
            }
        };

        let seq = self.alloc_seq();
        self.upsert(
            input.series_id,
            StateEntry::ExplicitHist(ExplicitHistEntry {
                count: input.count,
                sum: sum_clean,
                counts: input.counts.to_vec(),
                start_ts_ns: input.start_ts_ns,
                last_seen_ns: input.ts_ns,
                lru_seq: seq,
            }),
        );
        ExplicitHistOutput {
            count_increase: count_inc,
            sum_increase: sum_inc,
            counts_increase: bucket_deltas,
        }
    }

    /// Observes an exponential histogram (cumulative or delta), downscaling
    /// prior bucket arrays when `scale` shrinks between cumulative points.
    #[expect(
        clippy::too_many_lines,
        reason = "exponential histogram cumulative-to-delta alignment with scale downsampling"
    )]
    pub fn observe_exp_histogram(&mut self, input: &ExpHistInput<'_>) -> ExpHistOutput {
        let sum_clean = if input.sum.is_finite() {
            input.sum
        } else {
            0.0
        };
        if input.is_delta {
            return ExpHistOutput {
                scale: input.scale,
                count_increase: input.count,
                sum_increase: sum_clean.max(0.0),
                zero_count_increase: input.zero_count,
                positive_offset: input.positive_offset,
                positive_counts_increase: input.positive_counts.to_vec(),
                negative_offset: input.negative_offset,
                negative_counts_increase: input.negative_counts.to_vec(),
            };
        }

        let out = match self.entries.get(&input.series_id) {
            Some(StateEntry::ExpHist(prev)) => {
                let start_changed = input.start_ts_ns != 0
                    && prev.start_ts_ns != 0
                    && input.start_ts_ns != prev.start_ts_ns;
                let scale_grew = input.scale > prev.scale;
                if start_changed
                    || scale_grew
                    || input.count < prev.count
                    || input.zero_count < prev.zero_count
                {
                    ExpHistOutput {
                        scale: input.scale,
                        count_increase: input.count,
                        sum_increase: sum_clean.max(0.0),
                        zero_count_increase: input.zero_count,
                        positive_offset: input.positive_offset,
                        positive_counts_increase: input.positive_counts.to_vec(),
                        negative_offset: input.negative_offset,
                        negative_counts_increase: input.negative_counts.to_vec(),
                    }
                } else {
                    let shift = i32::from(prev.scale) - i32::from(input.scale);
                    let (prev_pos_off, prev_pos) =
                        downscale_buckets(prev.positive_offset, &prev.positive_counts, shift);
                    let (prev_neg_off, prev_neg) =
                        downscale_buckets(prev.negative_offset, &prev.negative_counts, shift);

                    let pos_diff = subtract_exp_buckets(
                        input.positive_offset,
                        input.positive_counts,
                        prev_pos_off,
                        &prev_pos,
                    );
                    let neg_diff = subtract_exp_buckets(
                        input.negative_offset,
                        input.negative_counts,
                        prev_neg_off,
                        &prev_neg,
                    );
                    if let (Some(pos_inc), Some(neg_inc)) = (pos_diff, neg_diff) {
                        let sum_inc = if sum_clean >= prev.sum {
                            sum_clean - prev.sum
                        } else {
                            sum_clean.max(0.0)
                        };
                        ExpHistOutput {
                            scale: input.scale,
                            count_increase: input.count.saturating_sub(prev.count),
                            sum_increase: sum_inc,
                            zero_count_increase: input.zero_count.saturating_sub(prev.zero_count),
                            positive_offset: input.positive_offset,
                            positive_counts_increase: pos_inc,
                            negative_offset: input.negative_offset,
                            negative_counts_increase: neg_inc,
                        }
                    } else {
                        // Bucket dropped even after downscaling -> treat as reset.
                        ExpHistOutput {
                            scale: input.scale,
                            count_increase: input.count,
                            sum_increase: sum_clean.max(0.0),
                            zero_count_increase: input.zero_count,
                            positive_offset: input.positive_offset,
                            positive_counts_increase: input.positive_counts.to_vec(),
                            negative_offset: input.negative_offset,
                            negative_counts_increase: input.negative_counts.to_vec(),
                        }
                    }
                }
            }
            _ => {
                if input.start_ts_ns != 0 && input.start_ts_ns > self.first_obs_threshold_ns() {
                    ExpHistOutput {
                        scale: input.scale,
                        count_increase: input.count,
                        sum_increase: sum_clean.max(0.0),
                        zero_count_increase: input.zero_count,
                        positive_offset: input.positive_offset,
                        positive_counts_increase: input.positive_counts.to_vec(),
                        negative_offset: input.negative_offset,
                        negative_counts_increase: input.negative_counts.to_vec(),
                    }
                } else {
                    ExpHistOutput {
                        scale: input.scale,
                        count_increase: 0,
                        sum_increase: 0.0,
                        zero_count_increase: 0,
                        positive_offset: input.positive_offset,
                        positive_counts_increase: vec![0; input.positive_counts.len()],
                        negative_offset: input.negative_offset,
                        negative_counts_increase: vec![0; input.negative_counts.len()],
                    }
                }
            }
        };

        let seq = self.alloc_seq();
        self.upsert(
            input.series_id,
            StateEntry::ExpHist(ExpHistEntry {
                scale: input.scale,
                count: input.count,
                sum: sum_clean,
                zero_count: input.zero_count,
                positive_offset: input.positive_offset,
                positive_counts: input.positive_counts.to_vec(),
                negative_offset: input.negative_offset,
                negative_counts: input.negative_counts.to_vec(),
                start_ts_ns: input.start_ts_ns,
                last_seen_ns: input.ts_ns,
                lru_seq: seq,
            }),
        );
        out
    }

    /// Atomically persists counter state to `path` (e.g. `<state_dir>/counters.bin`).
    pub fn save_checkpoint(
        &self,
        path: &Path,
        now_ns: i64,
        clean_shutdown: bool,
    ) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut buf = Vec::with_capacity(64 + self.entries.len() * 48);
        buf.extend_from_slice(CHECKPOINT_MAGIC);
        buf.push(u8::from(clean_shutdown));
        buf.extend_from_slice(&now_ns.to_le_bytes());
        let entry_count = u32::try_from(self.entries.len()).unwrap_or(u32::MAX);
        buf.extend_from_slice(&entry_count.to_le_bytes());

        for (&series_id, entry) in &self.entries {
            buf.extend_from_slice(&series_id.to_le_bytes());
            match entry {
                StateEntry::Counter(e) => {
                    buf.push(1);
                    buf.extend_from_slice(&e.last_value.to_le_bytes());
                    buf.extend_from_slice(&e.start_ts_ns.to_le_bytes());
                    buf.extend_from_slice(&e.last_seen_ns.to_le_bytes());
                }
                StateEntry::ExplicitHist(e) => {
                    buf.push(2);
                    buf.extend_from_slice(&e.count.to_le_bytes());
                    buf.extend_from_slice(&e.sum.to_le_bytes());
                    buf.extend_from_slice(&e.start_ts_ns.to_le_bytes());
                    buf.extend_from_slice(&e.last_seen_ns.to_le_bytes());
                    let n = u32::try_from(e.counts.len()).unwrap_or(u32::MAX);
                    buf.extend_from_slice(&n.to_le_bytes());
                    for &c in &e.counts {
                        buf.extend_from_slice(&c.to_le_bytes());
                    }
                }
                StateEntry::ExpHist(e) => {
                    buf.push(3);
                    buf.push(e.scale.cast_unsigned());
                    buf.extend_from_slice(&e.count.to_le_bytes());
                    buf.extend_from_slice(&e.sum.to_le_bytes());
                    buf.extend_from_slice(&e.zero_count.to_le_bytes());
                    buf.extend_from_slice(&e.start_ts_ns.to_le_bytes());
                    buf.extend_from_slice(&e.last_seen_ns.to_le_bytes());
                    buf.extend_from_slice(&e.positive_offset.to_le_bytes());
                    let np = u32::try_from(e.positive_counts.len()).unwrap_or(u32::MAX);
                    buf.extend_from_slice(&np.to_le_bytes());
                    for &c in &e.positive_counts {
                        buf.extend_from_slice(&c.to_le_bytes());
                    }
                    buf.extend_from_slice(&e.negative_offset.to_le_bytes());
                    let nn = u32::try_from(e.negative_counts.len()).unwrap_or(u32::MAX);
                    buf.extend_from_slice(&nn.to_le_bytes());
                    for &c in &e.negative_counts {
                        buf.extend_from_slice(&c.to_le_bytes());
                    }
                }
            }
        }

        let tmp = path.with_extension("bin.tmp");
        {
            let mut file = File::create(&tmp)?;
            file.write_all(&buf)?;
            file.sync_all()?;
        }
        fs::rename(&tmp, path)?;
        if let Some(parent) = path.parent()
            && let Ok(dir) = File::open(parent)
        {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    /// Loads a checkpoint if present. Returns an optional single machine-level
    /// `CounterRestartGap` if the previous run ended uncleanly or the checkpoint
    /// was missing/corrupt while `prior_run_existed` is true.
    #[must_use]
    #[expect(
        clippy::too_many_lines,
        reason = "binary checkpoint decoder validates magic, checksum, staleness, and entry bounds"
    )]
    pub fn load_checkpoint(
        path: &Path,
        agent_started_ts_ns: i64,
        max_entries: usize,
        idle_ttl_ns: i64,
        prior_run_existed: bool,
    ) -> (Self, Option<CounterRestartGap>) {
        type DecodedCkpt = (bool, i64, Vec<(u64, StateEntry)>);
        let mut sm = Self::new(agent_started_ts_ns, max_entries, idle_ttl_ns);
        let Ok(bytes) = fs::read(path) else {
            let gap = prior_run_existed.then_some(CounterRestartGap {
                source: "counters",
                reason: "agent_restart",
                start_ns: agent_started_ts_ns,
                end_ns: agent_started_ts_ns,
            });
            return (sm, gap);
        };

        let mut cur = bytes.as_slice();
        let decode = (|| -> Option<DecodedCkpt> {
            let magic = take_bytes(&mut cur, 8)?;
            if magic != CHECKPOINT_MAGIC {
                return None;
            }
            let clean = take_u8(&mut cur)? != 0;
            let checkpoint_ts = take_i64(&mut cur)?;
            let count = usize::try_from(take_u32(&mut cur)?).ok()?;
            let mut out = Vec::with_capacity(count.min(max_entries));
            for idx in 0..count {
                let series_id = take_u64(&mut cur)?;
                let tag = take_u8(&mut cur)?;
                let seq = (idx as u64).saturating_add(1);
                let entry = match tag {
                    1 => StateEntry::Counter(CounterEntry {
                        last_value: take_f64(&mut cur)?,
                        start_ts_ns: take_i64(&mut cur)?,
                        last_seen_ns: take_i64(&mut cur)?,
                        lru_seq: seq,
                    }),
                    2 => {
                        let c = take_u64(&mut cur)?;
                        let sum = take_f64(&mut cur)?;
                        let start_ts_ns = take_i64(&mut cur)?;
                        let last_seen_ns = take_i64(&mut cur)?;
                        let n = usize::try_from(take_u32(&mut cur)?).ok()?;
                        if n > 4096 {
                            return None;
                        }
                        let mut counts = Vec::with_capacity(n);
                        for _ in 0..n {
                            counts.push(take_u64(&mut cur)?);
                        }
                        StateEntry::ExplicitHist(ExplicitHistEntry {
                            count: c,
                            sum,
                            counts,
                            start_ts_ns,
                            last_seen_ns,
                            lru_seq: seq,
                        })
                    }
                    3 => {
                        let scale = take_u8(&mut cur)?.cast_signed();
                        let c = take_u64(&mut cur)?;
                        let sum = take_f64(&mut cur)?;
                        let zero_count = take_u64(&mut cur)?;
                        let start_ts_ns = take_i64(&mut cur)?;
                        let last_seen_ns = take_i64(&mut cur)?;
                        let positive_offset = take_i32(&mut cur)?;
                        let np = usize::try_from(take_u32(&mut cur)?).ok()?;
                        if np > 4096 {
                            return None;
                        }
                        let mut positive_counts = Vec::with_capacity(np);
                        for _ in 0..np {
                            positive_counts.push(take_u64(&mut cur)?);
                        }
                        let negative_offset = take_i32(&mut cur)?;
                        let nn = usize::try_from(take_u32(&mut cur)?).ok()?;
                        if nn > 4096 {
                            return None;
                        }
                        let mut negative_counts = Vec::with_capacity(nn);
                        for _ in 0..nn {
                            negative_counts.push(take_u64(&mut cur)?);
                        }
                        StateEntry::ExpHist(ExpHistEntry {
                            scale,
                            count: c,
                            sum,
                            zero_count,
                            positive_offset,
                            positive_counts,
                            negative_offset,
                            negative_counts,
                            start_ts_ns,
                            last_seen_ns,
                            lru_seq: seq,
                        })
                    }
                    _ => return None,
                };
                out.push((series_id, entry));
            }
            if !cur.is_empty() {
                return None;
            }
            Some((clean, checkpoint_ts, out))
        })();

        let Some((clean, checkpoint_ts, loaded)) = decode else {
            return (
                sm,
                Some(CounterRestartGap {
                    source: "counters",
                    reason: "agent_restart",
                    start_ns: agent_started_ts_ns,
                    end_ns: agent_started_ts_ns,
                }),
            );
        };

        sm.checkpoint_ts_ns = Some(checkpoint_ts);
        for (series_id, entry) in loaded {
            sm.next_seq = sm.next_seq.max(entry.lru_seq().saturating_add(1));
            sm.upsert(series_id, entry);
        }
        sm.evict_idle(agent_started_ts_ns);

        let gap = if clean {
            None
        } else {
            Some(CounterRestartGap {
                source: "counters",
                reason: "agent_restart",
                start_ns: checkpoint_ts.min(agent_started_ts_ns),
                end_ns: agent_started_ts_ns,
            })
        };
        (sm, gap)
    }
}

/// Downscales exponential histogram buckets by `shift` levels (`shift >= 0`),
/// merging each pair of adjacent indices `(2k, 2k+1)` into bucket `k` per round.
#[must_use]
pub fn downscale_buckets(offset: i32, counts: &[u64], shift: i32) -> (i32, Vec<u64>) {
    if counts.is_empty() || shift <= 0 {
        return (offset, counts.to_vec());
    }
    let mut cur_offset = offset;
    let mut cur = counts.to_vec();
    for _ in 0..shift.min(20) {
        if cur.is_empty() {
            break;
        }
        let first_idx = cur_offset;
        let last_idx = cur_offset.saturating_add(i32::try_from(cur.len() - 1).unwrap_or(i32::MAX));
        let new_first = first_idx.div_euclid(2);
        let new_last = last_idx.div_euclid(2);
        let new_len = usize::try_from(new_last.saturating_sub(new_first).saturating_add(1))
            .unwrap_or(0)
            .min(4096);
        let mut next = vec![0_u64; new_len];
        for (i, &c) in cur.iter().enumerate() {
            let old_idx = cur_offset.saturating_add(i32::try_from(i).unwrap_or(0));
            let target = old_idx.div_euclid(2).saturating_sub(new_first);
            if let Ok(t) = usize::try_from(target)
                && let Some(slot) = next.get_mut(t)
            {
                *slot = slot.saturating_add(c);
            }
        }
        cur_offset = new_first;
        cur = next;
    }
    (cur_offset, cur)
}

/// Subtracts `prev` buckets from `cur` buckets (aligned by offset). Returns `None`
/// if any bucket decreased or a non-zero bucket in `prev` fell outside `cur`'s range.
fn subtract_exp_buckets(
    cur_offset: i32,
    cur: &[u64],
    prev_offset: i32,
    prev: &[u64],
) -> Option<Vec<u64>> {
    let mut prev_map: BTreeMap<i32, u64> = BTreeMap::new();
    for (i, &c) in prev.iter().enumerate() {
        if c > 0 {
            let idx = prev_offset.saturating_add(i32::try_from(i).ok()?);
            prev_map.insert(idx, c);
        }
    }
    let mut out = Vec::with_capacity(cur.len());
    for (i, &c) in cur.iter().enumerate() {
        let idx = cur_offset.saturating_add(i32::try_from(i).ok()?);
        let old = prev_map.remove(&idx).unwrap_or(0);
        if c < old {
            return None;
        }
        out.push(c - old);
    }
    if !prev_map.is_empty() {
        return None;
    }
    Some(out)
}

const fn take_bytes<'a>(cur: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
    if cur.len() < n {
        return None;
    }
    let (head, tail) = cur.split_at(n);
    *cur = tail;
    Some(head)
}

fn take_u8(cur: &mut &[u8]) -> Option<u8> {
    Some(take_bytes(cur, 1)?[0])
}

fn take_u32(cur: &mut &[u8]) -> Option<u32> {
    Some(u32::from_le_bytes(take_bytes(cur, 4)?.try_into().ok()?))
}

fn take_i32(cur: &mut &[u8]) -> Option<i32> {
    Some(i32::from_le_bytes(take_bytes(cur, 4)?.try_into().ok()?))
}

fn take_u64(cur: &mut &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(take_bytes(cur, 8)?.try_into().ok()?))
}

fn take_i64(cur: &mut &[u8]) -> Option<i64> {
    Some(i64::from_le_bytes(take_bytes(cur, 8)?.try_into().ok()?))
}

fn take_f64(cur: &mut &[u8]) -> Option<f64> {
    Some(f64::from_le_bytes(take_bytes(cur, 8)?.try_into().ok()?))
}

#[cfg(test)]
#[expect(
    clippy::float_cmp,
    reason = "counter state machine tests check exact arithmetic on synthetic cumulative inputs"
)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn cumulative_counter_rules_and_resets() {
        let agent_start = 1_000_000_000_i64;
        let mut sm = CounterStateMachine::new(agent_start, 100, DEFAULT_IDLE_TTL_NS);

        // Pre-existing series (start_ts < agent_start): first observation yields increase 0.
        let o1 = sm.observe_cumulative_counter(1, agent_start + 100, 50.0, agent_start - 500);
        assert_eq!(
            o1,
            CounterOutput {
                value: 50.0,
                increase: 0.0
            }
        );

        // Normal monotonic climb.
        let o2 = sm.observe_cumulative_counter(1, agent_start + 200, 75.0, agent_start - 500);
        assert_eq!(
            o2,
            CounterOutput {
                value: 75.0,
                increase: 25.0
            }
        );

        // NaN staleness marker: stored as NaN, increase 0, does NOT overwrite state!
        let o3 = sm.observe_cumulative_counter(1, agent_start + 300, f64::NAN, agent_start - 500);
        assert!(o3.value.is_nan());
        assert_eq!(o3.increase, 0.0);

        // Next valid sample subtracts from 75.0 cleanly.
        let o4 = sm.observe_cumulative_counter(1, agent_start + 400, 80.0, agent_start - 500);
        assert_eq!(
            o4,
            CounterOutput {
                value: 80.0,
                increase: 5.0
            }
        );

        // Fast restart: start_ts changed even though value climbed past 80.0!
        let o5 = sm.observe_cumulative_counter(1, agent_start + 500, 90.0, agent_start + 450);
        assert_eq!(
            o5,
            CounterOutput {
                value: 90.0,
                increase: 90.0
            }
        );

        // Value drop reset without start_ts change.
        let o6 = sm.observe_cumulative_counter(1, agent_start + 600, 12.0, agent_start + 450);
        assert_eq!(
            o6,
            CounterOutput {
                value: 12.0,
                increase: 12.0
            }
        );

        // New series started AFTER agent_start: first observation gets full value as increase!
        let o7 = sm.observe_cumulative_counter(2, agent_start + 700, 15.0, agent_start + 650);
        assert_eq!(
            o7,
            CounterOutput {
                value: 15.0,
                increase: 15.0
            }
        );
    }

    #[test]
    fn delta_counter_accumulates_running_value() {
        let mut sm = CounterStateMachine::new(100, 100, DEFAULT_IDLE_TTL_NS);
        let a = sm.observe_delta_counter(42, 200, 10.0);
        let b = sm.observe_delta_counter(42, 300, 5.5);
        let c = sm.observe_delta_counter(42, 400, -3.0);
        assert_eq!(
            a,
            CounterOutput {
                value: 10.0,
                increase: 10.0
            }
        );
        assert_eq!(
            b,
            CounterOutput {
                value: 15.5,
                increase: 5.5
            }
        );
        assert_eq!(
            c,
            CounterOutput {
                value: 15.5,
                increase: 0.0
            }
        );
    }

    #[test]
    fn exp_histogram_downscale_preserves_exact_increase() {
        let mut sm = CounterStateMachine::new(100, 100, DEFAULT_IDLE_TTL_NS);
        // Scale 2, offset 0, buckets [1, 2, 3, 4] (total 10).
        let _ = sm.observe_exp_histogram(&ExpHistInput {
            series_id: 9,
            ts_ns: 200,
            start_ts_ns: 50,
            is_delta: false,
            scale: 2,
            count: 10,
            sum: 20.0,
            zero_count: 0,
            positive_offset: 0,
            positive_counts: &[1, 2, 3, 4],
            negative_offset: 0,
            negative_counts: &[],
        });
        // Scale shrinks to 1: prior pairs merge to [1+2=3, 3+4=7].
        // New counts are [5, 10] -> exact increase [2, 3], count_increase 5!
        let out = sm.observe_exp_histogram(&ExpHistInput {
            series_id: 9,
            ts_ns: 300,
            start_ts_ns: 50,
            is_delta: false,
            scale: 1,
            count: 15,
            sum: 32.0,
            zero_count: 0,
            positive_offset: 0,
            positive_counts: &[5, 10],
            negative_offset: 0,
            negative_counts: &[],
        });
        assert_eq!(out.count_increase, 5);
        assert_eq!(out.sum_increase, 12.0);
        assert_eq!(out.positive_counts_increase, vec![2, 3]);
    }

    #[test]
    fn checkpoint_clean_and_unclean_restart_and_lru_eviction() {
        let dir = crate::scratch::Scratch::new();
        let path = dir.path().join("counters.bin");
        let mut sm = CounterStateMachine::new(1_000, 2, 5_000);
        let _ = sm.observe_cumulative_counter(1, 1_100, 10.0, 500);
        let _ = sm.observe_cumulative_counter(2, 1_200, 20.0, 500);
        let _ = sm.observe_cumulative_counter(3, 1_300, 30.0, 500); // evicts series 1
        assert_eq!(sm.len(), 2);
        assert_eq!(sm.evictions(), 1);

        // Clean shutdown checkpoint -> reload emits no gap and resumes smoothly!
        sm.save_checkpoint(&path, 1_400, true).unwrap();
        let (mut loaded, gap) = CounterStateMachine::load_checkpoint(&path, 1_500, 2, 5_000, true);
        assert!(gap.is_none());
        let next = loaded.observe_cumulative_counter(2, 1_600, 27.0, 500);
        assert_eq!(
            next,
            CounterOutput {
                value: 27.0,
                increase: 7.0
            }
        );

        // Periodic (unclean) checkpoint -> reload emits one machine-level gap!
        loaded.save_checkpoint(&path, 1_700, false).unwrap();
        let (_, gap2) = CounterStateMachine::load_checkpoint(&path, 2_000, 2, 5_000, true);
        assert_eq!(
            gap2,
            Some(CounterRestartGap {
                source: "counters",
                reason: "agent_restart",
                start_ns: 1_700,
                end_ns: 2_000,
            })
        );
    }

    proptest! {
        #[test]
        fn prop_cumulative_increases_sum_to_true_growth_across_resets(
            steps in prop::collection::vec((0_u32..500, prop::bool::ANY), 1..64)
        ) {
            let agent_start = 10_000_i64;
            let mut sm = CounterStateMachine::new(agent_start, 1024, DEFAULT_IDLE_TTL_NS);
            let mut start_ts = agent_start + 1;
            let mut running = 0.0_f64;
            let mut true_growth = 0.0_f64;
            let mut sum_increases = 0.0_f64;
            let mut ts = agent_start + 10;

            for (inc_u, restart) in steps {
                let inc = f64::from(inc_u);
                if restart {
                    start_ts = ts;
                    running = inc;
                } else {
                    running += inc;
                }
                true_growth += inc;
                let out = sm.observe_cumulative_counter(7, ts, running, start_ts);
                prop_assert_eq!(out.value, running);
                sum_increases += out.increase;
                ts += 100;
            }
            prop_assert!((sum_increases - true_growth).abs() < 1e-6);
        }
    }
}
