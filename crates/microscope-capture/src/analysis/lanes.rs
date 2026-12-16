use foldhash::HashMap;

use super::query::{Cost, Look, Paths, Query, Selected, Source, each, select};
use super::{Keys, index};
use crate::CodeRole;
use crate::capture::Capture;
use crate::capture::records::NONE;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Costs {
    pub rows: Vec<Cost>,

    pub weight: u64,
}

#[expect(
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "a path holds only keys of `keys`, which the columns have an entry for each of, and direct Look fast paths avoid path materialization"
)]
#[must_use]
pub fn functions(capture: &Capture, keys: &Keys<'_>, query: &Query) -> Costs {
    let _span = crate::span!("analysis functions");
    let selected = select(capture, keys, query);
    let mut own = vec![0_u64; keys.count()];
    let mut total = vec![0_u64; keys.count()];

    let mut counted = vec![u32::MAX; keys.count()];
    let mut kept = 0;

    let no_task_rewrites = !keys.has_dispatch() && !keys.has_wrapper();
    let simple_fn =
        query.transforms.is_empty() && !query.by_task && query.by_label.is_none() && !query.calls;
    let direct_mode = if simple_fn {
        match query.look {
            Look::Native => 1,
            Look::Tasks if no_task_rewrites => 2,
            Look::Code if no_task_rewrites && !keys.has_interpreted() => 2,
            Look::Code if no_task_rewrites => 3,
            _ => 0,
        }
    } else {
        0_u8
    };

    if direct_mode == 1 || direct_mode == 2 {
        let skip_interpreted = direct_mode == 1 && keys.has_interpreted();
        for (entry, group) in selected.iter().enumerate() {
            let tag = index(entry);
            let weight = group.weight;
            kept += weight;
            let mut innermost = NONE;
            for frame in capture.stack_frames(group.stack) {
                for &k in keys.frame(frame) {
                    if skip_interpreted && keys.interpreted(k) {
                        continue;
                    }
                    if innermost == NONE {
                        innermost = k;
                    }
                    if counted[k as usize] != tag {
                        counted[k as usize] = tag;
                        total[k as usize] += weight;
                    }
                }
            }
            if innermost != NONE {
                own[innermost as usize] += weight;
            }
        }
    } else if direct_mode == 3 {
        let has_interpreter = keys.has_interpreter();
        let mut scratch: Vec<u32> = Vec::with_capacity(64);
        for (entry, group) in selected.iter().enumerate() {
            let tag = index(entry);
            let weight = group.weight;
            kept += weight;
            scratch.clear();
            let mut outermost_interp = None;
            for frame in capture.stack_frames(group.stack) {
                for &k in keys.frame(frame) {
                    if keys.interpreted(k) {
                        outermost_interp = Some(scratch.len());
                    }
                    scratch.push(k);
                }
            }
            let slice =
                outermost_interp.map_or(&scratch[..], |last_interp| &scratch[..=last_interp]);
            let mut innermost = NONE;
            for &k in slice {
                if outermost_interp.is_some()
                    && has_interpreter
                    && keys.role(k) == CodeRole::Interpreter
                {
                    continue;
                }
                if innermost == NONE {
                    innermost = k;
                }
                if counted[k as usize] != tag {
                    counted[k as usize] = tag;
                    total[k as usize] += weight;
                }
            }
            if innermost != NONE {
                own[innermost as usize] += weight;
            }
        }
    } else {
        let mut paths = Paths::new(capture, keys, query);
        for (entry, group) in selected.iter().enumerate() {
            let Some(path) = paths.of(group.stack, group.task, group.label, group.leaf) else {
                continue;
            };

            let weight = group.weight;
            kept += weight;
            let innermost = if query.invert {
                path.first()
            } else {
                path.last()
            };

            if let Some(&innermost) = innermost {
                own[innermost as usize] += weight;
            }

            let tag = index(entry);
            for &key in path {
                if counted[key as usize] != tag {
                    counted[key as usize] = tag;
                    total[key as usize] += weight;
                }
            }
        }
    }

    let mut costs: Vec<Cost> = (0..)
        .zip(own.into_iter().zip(total))
        .filter(|(_, (_, total))| *total > 0)
        .map(|(key, (own, total))| Cost { key, own, total })
        .collect();

    for cost in &costs {
        debug_assert!(
            cost.own <= cost.total && cost.total <= kept,
            "key {} costs {} own and {} total, of {kept} kept",
            cost.key,
            cost.own,
            cost.total
        );
    }

    costs.sort_unstable_by(|a, b| (b.own, b.total, a.key).cmp(&(a.own, a.total, b.key)));
    Costs {
        rows: costs,
        weight: kept,
    }
}

#[inline]
pub(in crate::analysis) fn bucket_index(
    time: i64,
    start: i64,
    span: u128,
    buckets: usize,
) -> usize {
    let offset = u128::try_from(i128::from(time) - i128::from(start)).unwrap_or(0);
    let count = buckets as u64;
    if let (Ok(off64), Ok(span64)) = (u64::try_from(offset), u64::try_from(span))
        && let Some(prod) = off64.checked_mul(count)
    {
        return usize::try_from(prod / span64)
            .unwrap_or(buckets - 1)
            .min(buckets - 1);
    }
    usize::try_from(offset * buckets as u128 / span)
        .unwrap_or(0)
        .min(buckets - 1)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OffCpuLane {
    pub thread: u32,
    pub blocked: Vec<u64>,
    pub preempted: Vec<u64>,
}

#[must_use]
pub fn off_cpu(capture: &Capture, query: &Query, buckets: usize) -> Vec<OffCpuLane> {
    let Some((start, end)) = query
        .range
        .filter(|(start, end)| end > start && buckets > 0)
    else {
        return Vec::new();
    };

    let span = u128::try_from(i128::from(end) - i128::from(start)).unwrap_or(1);
    let count = buckets as u128;

    let edges: Vec<i64> = (0..=buckets)
        .map(|slice| {
            let delta = i128::try_from(slice as u128 * span / count).unwrap_or(i128::MAX);
            i64::try_from(i128::from(start).saturating_add(delta)).unwrap_or(i64::MAX)
        })
        .collect();

    let mut lanes: std::collections::BTreeMap<u32, OffCpuLane> = std::collections::BTreeMap::new();
    for range in &capture.off_cpu_ranges {
        let thread = range.thread;
        if query
            .threads
            .as_ref()
            .is_some_and(|threads| !threads.contains(&thread))
        {
            continue;
        }

        let intervals = capture.thread_off_cpu(range);
        let first_iv =
            intervals.partition_point(|iv| iv.time.saturating_add_unsigned(iv.duration) <= start);
        let last_iv = intervals.time.partition_point(|&t| t < end);
        let Some(window) = intervals.get_slice(first_iv..last_iv.max(first_iv)) else {
            continue;
        };

        for interval in window {
            let left = interval.time;
            let back = left.saturating_add_unsigned(interval.duration);
            let (from, to) = (left.max(start), back.min(end));
            if from >= to {
                continue;
            }

            let lane = lanes.entry(thread).or_insert_with(|| OffCpuLane {
                thread,
                blocked: vec![0; buckets],
                preempted: vec![0; buckets],
            });
            let totals = if interval.preempted == 0 {
                &mut lane.blocked
            } else {
                &mut lane.preempted
            };

            let first = bucket_index(from, start, span, buckets);
            for (slice, total) in totals.iter_mut().enumerate().skip(first) {
                let edge_lo = edges[slice];
                if edge_lo >= to {
                    break;
                }
                let edge_hi = edges[slice + 1];
                let overlap = to.min(edge_hi) - from.max(edge_lo);
                *total += u64::try_from(overlap).unwrap_or(0);
            }
        }
    }

    lanes.into_values().collect()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Lanes {
    #[default]
    Threads,

    Tasks,
}

#[must_use]
pub fn off_cpu_lanes(capture: &Capture, query: &Query) -> Vec<u32> {
    let Some((start, end)) = query.range.filter(|(start, end)| end > start) else {
        return Vec::new();
    };
    let mut active = Vec::new();
    for range in &capture.off_cpu_ranges {
        let thread = range.thread;
        if query
            .threads
            .as_ref()
            .is_some_and(|threads| !threads.contains(&thread))
        {
            continue;
        }
        let any = capture.thread_off_cpu(range).iter().any(|interval| {
            let left = interval.time;
            let back = left.saturating_add_unsigned(interval.duration);
            left.max(start) < back.min(end)
        });
        if any {
            active.push(thread);
        }
    }
    active
}

#[must_use]
pub fn density_lanes(capture: &Capture, keys: &Keys<'_>, query: &Query, lanes: Lanes) -> Vec<u32> {
    let Some((start, end)) = query.range.filter(|(start, end)| end > start) else {
        return Vec::new();
    };
    let _ = (start, end);
    let by_task = lanes == Lanes::Tasks || query.source == Source::Waits;
    let no_transforms = query.transforms.is_empty();
    let mut paths = Paths::new(capture, keys, query);
    let mut kept: HashMap<(u32, u32, u32), bool> = HashMap::default();
    let count = if by_task {
        capture.tasks.len() + 1
    } else {
        capture.threads.len()
    };
    let mut seen = vec![false; count];
    each(capture, keys, query, |selected| {
        if !no_transforms {
            let task = if query.by_task { selected.task } else { NONE };
            let keep = *kept
                .entry((selected.stack, task, selected.label))
                .or_insert_with(|| {
                    paths
                        .of(selected.stack, task, selected.label, NONE)
                        .is_some()
                });
            if !keep {
                return;
            }
        }
        let lane = match (by_task, selected.task) {
            (true, NONE) => capture.tasks.len(),
            (true, task) => task as usize,
            (false, _) => selected.thread as usize,
        };
        if let Some(slot) = seen.get_mut(lane) {
            *slot = true;
        }
    });
    seen.into_iter()
        .enumerate()
        .filter_map(|(lane, active)| {
            if !active {
                return None;
            }
            Some(match (by_task, lane == capture.tasks.len()) {
                (true, true) => NONE,
                _ => index(lane),
            })
        })
        .collect()
}

#[must_use]
pub fn density(
    capture: &Capture,
    keys: &Keys<'_>,
    query: &Query,
    buckets: usize,
    lanes: Lanes,
) -> Vec<(u32, Vec<u64>)> {
    let _span = crate::span!("analysis density");
    let Some((start, end)) = query
        .range
        .filter(|(start, end)| end > start && buckets > 0)
    else {
        return Vec::new();
    };

    let by_task = lanes == Lanes::Tasks || query.source == Source::Waits;
    let span = u128::try_from(i128::from(end) - i128::from(start)).unwrap_or(1);
    let no_transforms = query.transforms.is_empty();
    let mut paths = Paths::new(capture, keys, query);

    let mut kept: HashMap<(u32, u32, u32), bool> = HashMap::default();
    let count = if by_task {
        capture.tasks.len() + 1
    } else {
        capture.threads.len()
    };

    let mut slices: Vec<Option<Vec<u64>>> = vec![None; count];

    #[expect(
        clippy::indexing_slicing,
        reason = "a lane is a task `validate` checked, the last for none, or a sample's thread, \
                  which `validate` checks too, and a bucket is capped below `buckets`"
    )]
    let tally = |selected: Selected| {
        if !no_transforms {
            let task = if query.by_task { selected.task } else { NONE };
            let keep = *kept
                .entry((selected.stack, task, selected.label))
                .or_insert_with(|| {
                    paths
                        .of(selected.stack, task, selected.label, NONE)
                        .is_some()
                });
            if !keep {
                return;
            }
        }

        let lane = match (by_task, selected.task) {
            (true, NONE) => capture.tasks.len(),
            (true, task) => task as usize,
            (false, _) => selected.thread as usize,
        };

        let bucket = bucket_index(selected.time, start, span, buckets);
        slices[lane].get_or_insert_with(|| vec![0; buckets])[bucket] += selected.weight;
    };
    each(capture, keys, query, tally);

    slices
        .into_iter()
        .enumerate()
        .filter_map(|(lane, slices)| {
            let lane = match (by_task, lane == capture.tasks.len()) {
                (true, true) => NONE,
                _ => index(lane),
            };

            Some((lane, slices?))
        })
        .collect()
}
