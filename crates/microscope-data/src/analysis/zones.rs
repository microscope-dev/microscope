//! Probe zone folding, latency statistics, and plot downsampling.
//!
//! Coalesces sub-pixel zones for timeline rendering, computes log-bucketed
//! duration histograms, and downsamples probe plot series without hiding spikes.

use std::collections::BTreeMap;

use foldhash::HashMap;

use crate::capture::Capture;
use crate::capture::records::{NONE, OffCpu};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZoneBlock {
    pub thread: u32,
    pub depth: u32,
    pub start: i64,
    pub end: i64,

    pub site: u32,

    pub value: u32,

    pub count: u32,

    pub flags: u32,

    pub covered: i64,
    pub blocked: i64,
    pub preempted: i64,

    pub chosen: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct ChosenZones<'a> {
    pub sites: &'a [u32],
    pub band: Option<(u64, u64)>,
}

fn off_cpu_within_cursor(
    spans: &[OffCpu],
    cursor: &mut usize,
    (start, end): (i64, i64),
) -> (i64, i64) {
    let ends = |span: &OffCpu| span.time.get().saturating_add_unsigned(span.duration.get());
    while *cursor < spans.len() && ends(&spans[*cursor]) <= start {
        *cursor += 1;
    }
    let (mut blocked, mut preempted) = (0, 0);
    for span in &spans[*cursor..] {
        if span.time.get() >= end {
            break;
        }
        let overlap = ends(span).min(end) - span.time.get().max(start);
        debug_assert!(overlap >= 0, "an off-CPU span outside the zone");
        if span.preempted == 0 {
            blocked += overlap;
        } else {
            preempted += overlap;
        }
    }

    (blocked, preempted)
}

/// Returns zone blocks for `range`, coalescing adjacent zones shorter than `fold`.
///
/// Coalescing never mixes `chosen` and unchosen zones so highlighted filter
/// matches remain visible even when zoomed out.
#[must_use]
pub fn zone_blocks(
    capture: &Capture,
    range: (i64, i64),
    threads: Option<&[u32]>,
    fold: i64,
    chosen: Option<ChosenZones<'_>>,
) -> Vec<ZoneBlock> {
    let mut blocks = Vec::new();
    let off_cpu: HashMap<u32, &[OffCpu]> = capture
        .off_cpu_ranges
        .iter()
        .map(|range| (range.thread.get(), capture.thread_off_cpu(range)))
        .collect();

    for zones in &capture.zone_ranges {
        let thread = zones.thread.get();
        if threads.is_some_and(|threads| !threads.contains(&thread)) {
            continue;
        }

        let spans = off_cpu.get(&thread).copied().unwrap_or_default();
        debug_assert!(
            spans
                .windows(2)
                .all(|pair| matches!(pair, [a, b] if a.time.get() <= b.time.get())),
            "a thread's off-CPU spans are out of order"
        );

        let row = capture.range_zones(zones);

        let first = row.partition_point(|zone| zone.end.get() <= range.0);
        let last = row.partition_point(|zone| zone.start.get() < range.1);
        #[expect(
            clippy::indexing_slicing,
            reason = "`partition_point` returns at most the length"
        )]
        let row = &row[first..last.max(first)];
        let mut span_cursor = row.first().map_or(0, |first_zone| {
            let s = first_zone.start.get();
            spans.partition_point(|span| {
                span.time.get().saturating_add_unsigned(span.duration.get()) <= s
            })
        });
        let mut run: Option<ZoneBlock> = None;
        for zone in row {
            let (blocked, preempted) = if spans.is_empty() {
                (0, 0)
            } else {
                off_cpu_within_cursor(spans, &mut span_cursor, (zone.start.get(), zone.end.get()))
            };
            let length = zone.end.get() - zone.start.get();
            let picked = chosen.is_some_and(|chosen| {
                chosen.sites.contains(&zone.site.get())
                    && chosen.band.is_none_or(|(low, high)| {
                        u64::try_from(length).is_ok_and(|length| (low..=high).contains(&length))
                    })
            });
            let block = ZoneBlock {
                thread,
                depth: zones.depth.get(),
                start: zone.start.get(),
                end: zone.end.get(),
                site: zone.site.get(),
                value: zone.value.get(),
                count: 1,
                flags: zone.flags.get(),
                covered: length,
                blocked,
                preempted,
                chosen: picked,
            };

            if block.end - block.start >= fold {
                blocks.extend(run.take());
                blocks.push(block);
                continue;
            }

            match &mut run {
                Some(run) if block.end - run.start <= fold && run.chosen == block.chosen => {
                    run.end = block.end;
                    run.count += 1;
                    run.flags |= block.flags;
                    run.covered += block.covered;
                    run.blocked += block.blocked;
                    run.preempted += block.preempted;
                    if run.site != block.site {
                        (run.site, run.value) = (NONE, NONE);
                    } else if run.value != block.value {
                        run.value = NONE;
                    }
                }
                _ => blocks.extend(run.replace(block)),
            }
        }

        blocks.extend(run);
    }

    blocks
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZoneAt {
    pub thread: u32,
    pub start: i64,
    pub end: i64,
    pub value: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZoneStats {
    pub count: u64,
    pub total: u64,
    pub flagged: u64,
    pub min: u64,
    pub median: u64,
    pub p90: u64,
    pub p99: u64,
    pub max: u64,

    pub histogram: Vec<(u64, u64)>,

    pub longest: Vec<ZoneAt>,

    pub banded: (u64, u64),

    pub shorter: u64,

    pub values: Vec<(u32, u64, u64)>,
}

const BUCKETS: usize = 32;
const LONGEST: usize = 10;

#[must_use]
pub fn zone_stats(
    capture: &Capture,
    sites: &[u32],
    (range, threads): ((i64, i64), Option<&[u32]>),
    band: Option<(u64, u64)>,
    rank_of: Option<u64>,
) -> ZoneStats {
    let _span = crate::span!("analysis zone stats");
    let mut found = Vec::new();
    let mut flagged = 0;

    for zones in &capture.zone_ranges {
        let thread = zones.thread.get();
        if threads.is_some_and(|threads| !threads.contains(&thread)) {
            continue;
        }

        let row = capture.range_zones(zones);
        let first = row.partition_point(|zone| zone.end.get() < range.0);
        let last = row.partition_point(|zone| zone.start.get() < range.1);
        #[expect(
            clippy::indexing_slicing,
            reason = "`partition_point` returns at most the length"
        )]
        for zone in &row[first..last.max(first)] {
            let end = zone.end.get();
            if sites.contains(&zone.site.get()) && range.0 <= end && zone.start.get() < range.1 {
                flagged += u64::from(zone.flags.get() != 0);
                found.push(ZoneAt {
                    thread,
                    start: zone.start.get(),
                    end,
                    value: zone.value.get(),
                });
            }
        }
    }

    let length = |zone: &ZoneAt| u64::try_from(zone.end - zone.start).unwrap_or(0);
    found.sort_by_key(|zone| std::cmp::Reverse(length(zone)));
    let lengths: Vec<u64> = found.iter().rev().map(length).collect();
    let Some((&min, &max)) = lengths.first().zip(lengths.last()) else {
        return ZoneStats::default();
    };

    #[expect(
        clippy::indexing_slicing,
        reason = "`lengths` is not empty, and the rank is clamped to its length"
    )]
    let at = |share: f64| {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "a rank within the zones"
        )]
        let rank = ((lengths.len() as f64 * share).ceil() as usize).clamp(1, lengths.len());
        lengths[rank - 1]
    };

    let mut value_map: HashMap<u32, (u64, u64)> = HashMap::default();
    for zone in found.iter().filter(|zone| zone.value != NONE) {
        let entry = value_map.entry(zone.value).or_insert((0, 0));
        entry.0 += length(zone);
        entry.1 += 1;
    }
    let mut values: Vec<(u32, u64, u64)> = value_map
        .into_iter()
        .map(|(v, (tot, cnt))| (v, tot, cnt))
        .collect();

    values.sort_unstable_by(|a, b| (b.1, a.0).cmp(&(a.1, b.0)));
    let in_band =
        |zone: &&ZoneAt| band.is_none_or(|(low, high)| (low..=high).contains(&length(zone)));
    let banded = found
        .iter()
        .filter(in_band)
        .fold((0, 0), |(count, total), zone| {
            (count + 1, total + length(zone))
        });
    let shorter = rank_of.map_or(0, |of| lengths.partition_point(|&each| each < of) as u64);
    let longest = found
        .iter()
        .filter(in_band)
        .take(LONGEST)
        .copied()
        .collect();
    ZoneStats {
        count: lengths.len() as u64,
        total: lengths.iter().sum(),
        flagged,
        min,
        median: at(0.5),
        p90: at(0.9),
        p99: at(0.99),
        max,
        histogram: histogram(&lengths, min, max),
        longest,
        banded,
        shorter,
        values,
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "bucket edges are approximate by nature"
)]
#[expect(
    clippy::indexing_slicing,
    reason = "`buckets` has `BUCKETS` entries, and a bucket stays below that"
)]
fn histogram(lengths: &[u64], min: u64, max: u64) -> Vec<(u64, u64)> {
    if min == max {
        return vec![(min, lengths.len() as u64)];
    }

    let (low, high) = ((min.max(1) as f64).ln(), (max as f64).ln());
    let edge = |bucket: usize| {
        if bucket == 0 {
            min
        } else {
            (low + (high - low) * bucket as f64 / BUCKETS as f64).exp() as u64
        }
    };

    let mut buckets: Vec<(u64, u64)> = (0..BUCKETS).map(|bucket| (edge(bucket), 0)).collect();
    let mut bucket = 0;
    for &length in lengths {
        while bucket + 1 < BUCKETS && length >= buckets[bucket + 1].0 {
            bucket += 1;
        }

        buckets[bucket].1 += 1;
    }

    buckets
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlotSeries {
    pub name: u32,

    pub values: u64,
    pub unshown: u64,

    pub bins: Vec<PlotBin>,

    pub held: Option<f64>,

    pub continues: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlotBin {
    pub time: i64,
    pub first: f64,
    pub last: f64,
    pub low: f64,
    pub high: f64,
}

/// Downsamples probe plots into per-bin `(first, last, low, high)` envelopes.
///
/// Also scans outside `range` to populate `held` (last finite value before
/// `range.0`) and `continues` so step plots extend cleanly to viewport edges.
#[must_use]
pub fn plot_series(
    capture: &Capture,
    range: (i64, i64),
    threads: Option<&[u32]>,
    bins: usize,
) -> Vec<PlotSeries> {
    let name_of = |site: u32| {
        if site == NONE {
            NONE
        } else {
            capture.site(site).name.get()
        }
    };

    let mut edges: BTreeMap<u32, (Option<(i64, f64)>, bool)> = BTreeMap::new();
    let mut by_name: BTreeMap<u32, Vec<(i64, f64)>> = BTreeMap::new();

    for plot in capture
        .plots
        .iter()
        .filter(|plot| threads.is_none_or(|threads| threads.contains(&plot.thread.get())))
    {
        let (time, value) = (plot.time.get(), f64::from_bits(plot.value.get()));
        let name = name_of(plot.site.get());
        if time < range.0 {
            if value.is_finite() {
                let held = &mut edges.entry(name).or_default().0;
                if held.is_none_or(|(at, _)| at <= time) {
                    *held = Some((time, value));
                }
            }
        } else if time >= range.1 {
            edges.entry(name).or_default().1 = true;
        } else {
            by_name.entry(name).or_default().push((time, value));
        }
    }

    let width = u128::try_from((i128::from(range.1) - i128::from(range.0)).max(1)).unwrap_or(1);
    let n_bins = bins.max(1);
    let mut series: Vec<PlotSeries> = Vec::with_capacity(by_name.len().max(edges.len()));

    for (name, mut pts) in by_name {
        pts.sort_by_key(|&(time, _)| time);
        let mut s = PlotSeries {
            name,
            values: 0,
            unshown: 0,
            bins: Vec::new(),
            held: None,
            continues: false,
        };
        let mut last_bin = usize::MAX;
        for (time, value) in pts {
            if !value.is_finite() {
                s.unshown += 1;
                continue;
            }
            s.values += 1;
            let bin = super::query::bucket_index(time, range.0, width, n_bins);
            match s.bins.last_mut() {
                Some(open) if bin == last_bin => {
                    open.last = value;
                    open.low = open.low.min(value);
                    open.high = open.high.max(value);
                }
                _ => s.bins.push(PlotBin {
                    time,
                    first: value,
                    last: value,
                    low: value,
                    high: value,
                }),
            }
            last_bin = bin;
        }
        if let Some(&(held, continues)) = edges.get(&name) {
            s.held = held.map(|(_, value)| value);
            s.continues = continues;
        }
        series.push(s);
    }

    for (&name, &(held, continues)) in &edges {
        if held.is_some() && series.iter().all(|series| series.name != name) {
            series.push(PlotSeries {
                name,
                values: 0,
                unshown: 0,
                bins: Vec::new(),
                held: held.map(|(_, value)| value),
                continues,
            });
        }
    }

    series.sort_by(|a, b| capture.string(a.name).cmp(capture.string(b.name)));
    series
}

#[must_use]
pub fn sites_named(capture: &Capture, name: &str) -> Vec<u32> {
    (0..)
        .zip(&capture.sites)
        .filter(|(_, site)| capture.string(site.name.get()) == name)
        .map(|(row, _)| row)
        .collect()
}
