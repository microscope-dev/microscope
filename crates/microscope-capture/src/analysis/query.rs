//! Filtering, stack rewriting, and aggregation queries over a `Capture`.
//!
//! Every query selects samples (or task waits, plus optional syscall leaves),
//! rewrites each stack according to `Look` and `Transform`, and aggregates into
//! a flat `CallTree`, per-key `Costs`, or time-bucketed timeline lanes.

use std::collections::BTreeMap;

use foldhash::HashMap;
use serde::Deserialize;

use super::{Keys, index};
use crate::CodeRole;
use crate::capture::Capture;
use crate::capture::records::{FrameKind, NONE, UNSEEN};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Source {
    #[default]
    Samples,

    Waits,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Query {
    pub source: Source,

    pub range: Option<(i64, i64)>,

    pub threads: Option<Vec<u32>>,

    pub tasks: Option<Vec<u32>>,

    pub labels: Vec<(String, String)>,
    pub transforms: Vec<Transform>,

    pub invert: bool,

    pub look: Look,

    pub by_task: bool,

    pub by_label: Option<String>,

    pub zones: Option<ZoneScope>,

    pub during: Option<Vec<u32>>,

    pub calls: bool,

    /// Optional 0-based event index filter for multi-event recordings.
    pub event: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ZoneScope {
    pub sites: Vec<u32>,

    pub band: Option<(u64, u64)>,

    pub outside: bool,
}

impl ZoneScope {
    fn holds(&self, start: i64, end: i64) -> bool {
        let Some((shortest, longest)) = self.band else {
            return !self.outside;
        };

        let length = u64::try_from(end - start).unwrap_or(0);
        (shortest..=longest).contains(&length) != self.outside
    }

    fn spans(&self, capture: &Capture, thread: u32) -> Vec<(i64, i64)> {
        let mut spans: Vec<(i64, i64)> = Vec::new();
        for zones in capture
            .zone_ranges
            .iter()
            .filter(|zones| zones.thread == thread)
        {
            for zone in capture.range_zones(zones) {
                let (start, end) = (zone.start, zone.end);
                if self.sites.contains(&zone.site) && end > start && self.holds(start, end) {
                    spans.push((start, end));
                }
            }
        }

        merged(spans)
    }
}

fn merged(mut spans: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    spans.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        match merged.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }

    debug_assert!(
        merged
            .windows(2)
            .all(|pair| matches!(pair, [a, b] if a.1 < b.0)),
        "merged spans overlap"
    );
    merged
}

fn call_spans(capture: &Capture, rows: &[u32]) -> HashMap<u32, Vec<(i64, i64)>> {
    let mut spans: HashMap<u32, Vec<(i64, i64)>> = HashMap::default();
    for call in rows
        .iter()
        .filter_map(|&row| capture.syscalls.get(row as usize))
    {
        let (entered, exited) = (call.entered, call.exited);
        let start = if entered == UNSEEN { exited } else { entered };
        let end = if exited == UNSEEN { i64::MAX } else { exited };
        if start != UNSEEN && end > start {
            spans.entry(call.thread).or_default().push((start, end));
        }
    }

    spans
        .into_iter()
        .map(|(thread, spans)| (thread, merged(spans)))
        .collect()
}

struct Inside {
    spans: Vec<(i64, i64)>,
    next: usize,
}

impl Inside {
    const fn new(spans: Vec<(i64, i64)>) -> Self {
        Self { spans, next: 0 }
    }

    const fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    fn holds(&mut self, time: i64) -> bool {
        while self
            .spans
            .get(self.next)
            .is_some_and(|&(_, end)| end <= time)
        {
            self.next += 1;
        }

        self.spans
            .get(self.next)
            .is_some_and(|&(start, _)| start <= time)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Look {
    #[default]
    Native,

    Tasks,

    Code,
}

/// Frame metadata needed to apply [`Look`] stack-visibility rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameMeta {
    pub interpreted: bool,
    pub role: CodeRole,
}

impl FrameMeta {
    #[must_use]
    pub const fn from_frame(kind: FrameKind, role: CodeRole) -> Self {
        Self {
            interpreted: matches!(kind, FrameKind::Interpreted),
            role,
        }
    }
}

/// Output step emitted by [`filter_stack_frames`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackStep<T> {
    /// An original frame kept from the input stack.
    Frame(T),
    /// Collapsed async runtime machinery between `CodeRole::Dispatch` and the task's entry frame
    /// `T`, rendered as a synthetic task frame.
    TaskOf(T),
}

/// Applies [`Look`] visibility rules in place to a **callee-to-caller** (leaf-first) stack.
///
/// Safety invariants:
/// - Under [`Look::Code`], if no frame is `interpreted`, native and interpreter frames are never
///   stripped so native-only processes and partial unwinds are never blanked.
/// - Under [`Look::Native`], interpreted frames are only stripped when at least one non-interpreted
///   frame exists, so interpreted-only stacks are never blanked.
pub fn filter_callee_to_caller<T: Copy>(
    look: Look,
    path: &mut Vec<T>,
    meta: impl Fn(T) -> FrameMeta,
    task_frame: impl Fn(T) -> Option<T>,
) {
    match look {
        Look::Native => {
            if path.iter().any(|&item| !meta(item).interpreted) {
                path.retain(|&item| !meta(item).interpreted);
            }
        }
        Look::Tasks => {
            rewrite_tasks(path, &meta, &task_frame);
        }
        Look::Code => {
            rewrite_tasks(path, &meta, &task_frame);
            rewrite_code(path, &meta);
        }
    }
}

/// Applies [`Look`] visibility rules to a **root-to-leaf** stack (as stored in fleet telemetry)
/// and returns the kept frames and any collapsed async task markers in root-to-leaf order.
///
/// When `root_to_leaf` is non-empty, the returned stack is guaranteed non-empty: if filtering
/// would drop every frame (for example, a stack consisting solely of `CodeRole::Wrapper` frames),
/// the original frames are returned untouched.
#[must_use]
pub fn filter_stack_frames<T: Copy>(
    look: Look,
    root_to_leaf: &[T],
    meta: impl Fn(T) -> FrameMeta,
) -> Vec<StackStep<T>> {
    if root_to_leaf.is_empty() {
        return Vec::new();
    }
    let mut path: Vec<StackStep<T>> = root_to_leaf
        .iter()
        .rev()
        .copied()
        .map(StackStep::Frame)
        .collect();
    filter_callee_to_caller(
        look,
        &mut path,
        |step| match step {
            StackStep::Frame(frame) => meta(frame),
            StackStep::TaskOf(_) => FrameMeta {
                interpreted: false,
                role: CodeRole::Ordinary,
            },
        },
        |step| match step {
            StackStep::Frame(frame) => Some(StackStep::TaskOf(frame)),
            StackStep::TaskOf(_) => None,
        },
    );
    if path.is_empty() {
        return root_to_leaf.iter().copied().map(StackStep::Frame).collect();
    }
    path.reverse();
    path
}

fn rewrite_tasks<T: Copy>(
    path: &mut Vec<T>,
    meta: &impl Fn(T) -> FrameMeta,
    task_frame: &impl Fn(T) -> Option<T>,
) {
    if let Some(dispatch) = path
        .iter()
        .position(|&item| meta(item).role == CodeRole::Dispatch)
    {
        path.truncate(dispatch + 1);
        let machinery = |item: &T| {
            matches!(
                meta(*item).role,
                CodeRole::RuntimeInternal | CodeRole::Library | CodeRole::Wrapper
            )
        };
        if let Some((root, &item)) = path
            .iter()
            .enumerate()
            .take(dispatch)
            .rfind(|(_, item)| !machinery(item))
            && let Some(task) = task_frame(item)
        {
            path.splice(root + 1..dispatch, [task]);
        }
    }
    path.retain(|&item| meta(item).role != CodeRole::Wrapper);
}

fn rewrite_code<T: Copy>(path: &mut Vec<T>, meta: &impl Fn(T) -> FrameMeta) {
    let Some(outermost) = path.iter().rposition(|&item| meta(item).interpreted) else {
        return;
    };
    path.truncate(outermost + 1);
    path.retain(|&item| meta(item).role != CodeRole::Interpreter);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transform {
    Focus(Vec<u32>),

    Merge(u32),

    Drop(u32),

    CollapseRecursion(Vec<u32>),

    CollapseCycles,
}

/// Flat, structure-of-arrays call tree laid out in depth-first preorder.
///
/// Each node `i` owns the contiguous subtree `i..end[i]`, with sibling subtrees
/// ordered by descending `total` weight and `parent[i] == NONE` for roots.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallTree {
    pub key: Vec<u32>,

    pub parent: Vec<u32>,
    pub depth: Vec<u32>,

    pub own: Vec<u64>,

    pub total: Vec<u64>,

    pub end: Vec<u32>,

    pub weight: u64,
    pub samples: u64,
}

impl CallTree {
    #[must_use]
    pub const fn len(&self) -> usize {
        self.key.len()
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.key.is_empty()
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "`aggregate` gives every column an entry per node, and a node's caller precedes it"
    )]
    fn check_invariants(&self) {
        let mut children = vec![0_u64; self.len()];
        let mut roots = 0_u64;
        for position in 0..self.len() {
            let (parent, end) = (self.parent[position], self.end[position] as usize);
            debug_assert!(
                position < end && end <= self.len(),
                "node {position} ends at {end}, outside the {} nodes",
                self.len()
            );
            if parent == NONE {
                debug_assert_eq!(self.depth[position], 0, "root {position} is not at depth 0");
                roots += self.total[position];
                continue;
            }

            let caller = parent as usize;
            debug_assert!(
                caller < position && end <= self.end[caller] as usize,
                "node {position}, ending at {end}, lies outside its caller {caller}'s subtree"
            );
            debug_assert_eq!(
                self.depth[position],
                self.depth[caller] + 1,
                "node {position} is not one deeper than its caller {caller}"
            );
            children[caller] += self.total[position];
        }

        for (position, ((&total, &own), &children)) in
            self.total.iter().zip(&self.own).zip(&children).enumerate()
        {
            debug_assert_eq!(
                total,
                own + children,
                "node {position}'s total is not its own weight and its children's"
            );
        }

        debug_assert!(
            roots <= self.weight,
            "the roots total {roots}, more than the {} the query kept",
            self.weight
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cost {
    pub key: u32,

    pub own: u64,

    pub total: u64,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Selected {
    pub(super) time: i64,

    pub(super) thread: u32,
    pub(super) task: u32,

    pub(super) label: u32,
    pub(super) stack: u32,
    pub(super) weight: u64,
}

struct OpenLabels<'s> {
    spans: &'s [(i64, i64, u32)],
    next: usize,
    open: Vec<(i64, u32)>,
}

impl<'s> OpenLabels<'s> {
    const fn new(spans: &'s [(i64, i64, u32)]) -> Self {
        Self {
            spans,
            next: 0,
            open: Vec::new(),
        }
    }

    fn at(&mut self, time: i64) -> impl Iterator<Item = u32> + '_ {
        while let Some(&(start, end, label)) = self.spans.get(self.next)
            && start <= time
        {
            self.open.push((end, label));
            self.next += 1;
        }

        self.open.retain(|(end, _)| *end > time);
        self.open.iter().map(|(_, label)| *label)
    }
}

struct LabelQuery<'a> {
    required: Vec<u32>,
    by: Option<&'a str>,

    carried: Vec<u32>,
}

impl<'a> LabelQuery<'a> {
    fn new(keys: &Keys<'_>, query: &'a Query) -> Option<Self> {
        let required = query
            .labels
            .iter()
            .map(|(key, value)| keys.label(key, Some(value)))
            .collect::<Option<Vec<u32>>>()?;
        Some(Self {
            required,
            by: query.by_label.as_deref(),
            carried: Vec::new(),
        })
    }

    const fn active(&self) -> bool {
        !self.required.is_empty() || self.by.is_some()
    }

    fn judge(&self, keys: &Keys<'_>) -> Option<u32> {
        if !self
            .required
            .iter()
            .all(|label| self.carried.contains(label))
        {
            return None;
        }

        Some(self.by.map_or(NONE, |by| {
            let label = self
                .carried
                .iter()
                .copied()
                .rfind(|&label| keys.label_of(label).0 == by)
                .or_else(|| keys.label(by, None));
            keys.label_key(label.unwrap_or(NONE))
        }))
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "handles both sample and wait selection with thread, task, zone, label, and event filters"
)]
pub(super) fn each(
    capture: &Capture,
    keys: &Keys<'_>,
    query: &Query,
    mut take: impl FnMut(Selected),
) {
    let Some(mut labels) = LabelQuery::new(keys, query) else {
        return;
    };

    let task_kept = |task: u32| {
        query
            .tasks
            .as_ref()
            .is_none_or(|tasks| tasks.contains(&task))
    };

    let during = query.during.as_ref().map(|rows| call_spans(capture, rows));
    match query.source {
        Source::Samples => {
            for range in &capture.sample_ranges {
                let thread = range.thread;
                if query
                    .threads
                    .as_ref()
                    .is_some_and(|threads| !threads.contains(&thread))
                {
                    continue;
                }

                let mut open = OpenLabels::new(keys.spans(thread));

                let mut inside = query
                    .zones
                    .as_ref()
                    .map(|scope| Inside::new(scope.spans(capture, thread)));
                let mut calling = during
                    .as_ref()
                    .map(|spans| Inside::new(spans.get(&thread).cloned().unwrap_or_default()));
                if inside.as_ref().is_some_and(Inside::is_empty)
                    || calling.as_ref().is_some_and(Inside::is_empty)
                {
                    continue;
                }

                let samples = capture.thread_samples(range);
                let sample_events = capture.thread_sample_events(range);
                let wanted_event = query.event.unwrap_or(0);
                let filter_event = !capture.sample_events.is_empty() || query.event.is_some();
                let window = time_bounds(samples.time, query.range);
                let offset = window.start;
                for (idx, sample) in samples.slice(window).iter().enumerate() {
                    if filter_event {
                        let event = sample_events.get(offset + idx).copied().unwrap_or(0);
                        if event != wanted_event {
                            continue;
                        }
                    }
                    let (stack, task, time) = (sample.stack, sample.task, sample.time);
                    if stack == NONE || !task_kept(task) {
                        continue;
                    }

                    if inside.as_mut().is_some_and(|inside| !inside.holds(time))
                        || calling.as_mut().is_some_and(|calling| !calling.holds(time))
                    {
                        continue;
                    }

                    let label = if labels.active() {
                        labels.carried.clear();
                        labels.carried.extend_from_slice(keys.task_labels(task));
                        labels.carried.extend(open.at(time));
                        let Some(judged) = labels.judge(keys) else {
                            continue;
                        };

                        judged
                    } else {
                        NONE
                    };

                    take(Selected {
                        time,
                        thread,
                        task,
                        label,
                        stack,
                        weight: sample.weight,
                    });
                }
            }
        }
        Source::Waits => {
            if query.zones.is_some() || during.is_some() {
                return;
            }

            let waits = &capture.task_waits;
            let window = time_bounds(&waits.time, query.range);
            for wait in waits.slice(window) {
                let (stack, task) = (wait.stack, wait.task);
                if stack == NONE || !task_kept(task) {
                    continue;
                }

                let label = if labels.active() {
                    labels.carried.clear();
                    labels.carried.extend_from_slice(keys.task_labels(task));
                    let Some(judged) = labels.judge(keys) else {
                        continue;
                    };

                    judged
                } else {
                    NONE
                };

                take(Selected {
                    time: wait.time,
                    thread: NONE,
                    task,
                    label,
                    stack,
                    weight: wait.weight,
                });
            }
        }
    }
}

#[must_use]
pub fn syscalls(capture: &Capture, keys: &Keys<'_>, query: &Query) -> Vec<bool> {
    let _span = crate::span!("analysis syscalls");
    let mut kept = vec![false; capture.syscalls.len()];
    kept_calls(capture, keys, query, |row, _| {
        if let Some(slot) = kept.get_mut(row) {
            *slot = true;
        }
    });
    kept
}

fn kept_calls(capture: &Capture, keys: &Keys<'_>, query: &Query, mut take: impl FnMut(usize, u32)) {
    let Some(mut labels) = LabelQuery::new(keys, query) else {
        return;
    };

    let paths_of = Query {
        by_task: false,
        by_label: None,
        ..query.clone()
    };
    let mut paths = Paths::new(capture, keys, &paths_of);

    let mut threads: BTreeMap<u32, Vec<(i64, usize)>> = BTreeMap::new();
    for (row, call) in capture.syscalls.iter().enumerate() {
        let time = if call.exited == UNSEEN {
            call.entered
        } else {
            call.exited
        };
        let thread = call.thread;
        let shown = query
            .threads
            .as_ref()
            .is_none_or(|threads| threads.contains(&thread));
        let inside = query
            .range
            .is_none_or(|(start, end)| (start..end).contains(&time));
        let named = query.during.as_ref().is_none_or(|rows| {
            u32::try_from(row).is_ok_and(|row| rows.binary_search(&row).is_ok())
        });
        if shown && inside && named && time != UNSEEN {
            threads.entry(thread).or_default().push((time, row));
        }
    }

    let no_transforms = query.transforms.is_empty();
    let mut kept_cache: HashMap<(u32, u32), bool> = HashMap::default();
    for (thread, mut calls) in threads {
        calls.sort_unstable();
        let mut open = OpenLabels::new(keys.spans(thread));
        let mut inside = query
            .zones
            .as_ref()
            .map(|scope| Inside::new(scope.spans(capture, thread)));
        for (time, row) in calls {
            if inside.as_mut().is_some_and(|inside| !inside.holds(time)) {
                continue;
            }

            let label = if labels.active() {
                labels.carried.clear();
                labels.carried.extend(open.at(time));
                let Some(judged) = labels.judge(keys) else {
                    continue;
                };
                judged
            } else {
                NONE
            };

            let Some(call) = capture.syscalls.get(row) else {
                continue;
            };
            if no_transforms {
                take(row, label);
            } else {
                let stack = call.stack;
                let leaf = keys.syscall(call.abi, call.number);
                let keep = *kept_cache
                    .entry((stack, leaf))
                    .or_insert_with(|| paths.of(stack, NONE, NONE, leaf).is_some());
                if keep {
                    take(row, label);
                }
            }
        }
    }
}

/// Turns kept syscalls into synthetic leaf groups weighted by uncovered wall time.
///
/// Any sample weight recorded on the same thread during `[entered, exited)` is
/// subtracted so on-CPU time already attributed to samples is not double-counted.
fn call_groups(capture: &Capture, keys: &Keys<'_>, query: &Query) -> Vec<Group> {
    if query.event.unwrap_or(0) != 0 {
        return Vec::new();
    }
    let by_thread: HashMap<u32, (crate::capture::records::SamplesView<'_>, &[u32])> = capture
        .sample_ranges
        .iter()
        .map(|range| {
            (
                range.thread,
                (
                    capture.thread_samples(range),
                    capture.thread_sample_events(range),
                ),
            )
        })
        .collect();
    let mut groups = Vec::new();
    kept_calls(capture, keys, query, |row, label| {
        let Some(call) = capture.syscalls.get(row) else {
            return;
        };

        let (entered, exited) = (call.entered, call.exited);
        if entered == UNSEEN || exited == UNSEEN || exited <= entered {
            return;
        }

        let sampled: u64 = by_thread.get(&call.thread).map_or(0, |&(samples, events)| {
            let window = time_bounds(samples.time, Some((entered, exited)));
            let offset = window.start;
            samples
                .slice(window)
                .iter()
                .enumerate()
                .filter(|&(idx, _)| events.get(offset + idx).copied().unwrap_or(0) == 0)
                .map(|(_, sample)| sample.weight)
                .sum()
        });
        let weight = (exited - entered).unsigned_abs().saturating_sub(sampled);
        if weight > 0 {
            groups.push(Group {
                stack: call.stack,
                task: NONE,
                label,
                leaf: keys.syscall(call.abi, call.number),
                weight,
                count: 0,
            });
        }
    });

    groups
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Group {
    pub(super) stack: u32,
    pub(super) task: u32,
    pub(super) label: u32,

    pub(super) leaf: u32,
    pub(super) weight: u64,
    pub(super) count: u32,
}

pub(super) fn select(capture: &Capture, keys: &Keys<'_>, query: &Query) -> Vec<Group> {
    let mut selected = select_samples(capture, keys, query);
    if query.calls && query.source == Source::Samples {
        selected.extend(call_groups(capture, keys, query));
    }

    selected
}

fn select_samples(capture: &Capture, keys: &Keys<'_>, query: &Query) -> Vec<Group> {
    if query.by_task || query.by_label.is_some() {
        let mut by: HashMap<(u32, u32, u32), (u64, u32)> = HashMap::default();
        each(capture, keys, query, |selected| {
            let task = if query.by_task { selected.task } else { NONE };
            let entry = by
                .entry((selected.stack, task, selected.label))
                .or_default();
            entry.0 += selected.weight;
            entry.1 += 1;
        });
        let mut selected: Vec<Group> = by
            .into_iter()
            .map(|((stack, task, label), (weight, count))| Group {
                stack,
                task,
                label,
                leaf: NONE,
                weight,
                count,
            })
            .collect();
        selected.sort_unstable();
        return selected;
    }

    let mut weights = vec![0_u64; capture.stacks.len()];
    let mut counts = vec![0_u32; capture.stacks.len()];
    #[expect(
        clippy::indexing_slicing,
        reason = "`each` passes only stacks other than `NONE`, which `validate` checks"
    )]
    let tally = |selected: Selected| {
        weights[selected.stack as usize] += selected.weight;
        counts[selected.stack as usize] += 1;
    };
    each(capture, keys, query, tally);
    weights
        .into_iter()
        .zip(counts)
        .enumerate()
        .filter(|(_, (weight, _))| *weight > 0)
        .map(|(stack, (weight, count))| Group {
            stack: index(stack),
            task: NONE,
            label: NONE,
            leaf: NONE,
            weight,
            count,
        })
        .collect()
}

fn time_bounds(times: &[i64], range: Option<(i64, i64)>) -> std::ops::Range<usize> {
    let Some((start, end)) = range else {
        return 0..times.len();
    };
    let first = times.partition_point(|&t| t < start);
    let last = times.partition_point(|&t| t < end);
    first..last.max(first)
}

pub(super) struct Paths<'a> {
    capture: &'a Capture,
    keys: &'a Keys<'a>,
    query: &'a Query,
    path: Vec<u32>,

    on_path: Vec<u32>,
}

/// Collapses call cycles by rewinding to each repeated key's first index,
/// resetting only touched `on_path` slots to stay `O(path.len())`.
#[expect(
    clippy::indexing_slicing,
    reason = "every key on the path is below `keys`, which `on_path` covers, and a \
              position on it is below `kept`, which never passes `at`"
)]
fn erase_cycles(path: &mut Vec<u32>, on_path: &mut Vec<u32>, keys: usize) {
    if on_path.len() < keys {
        on_path.resize(keys, NONE);
    }

    let mut kept = 0;
    for at in 0..path.len() {
        let key = path[at];
        match on_path[key as usize] {
            NONE => {
                on_path[key as usize] = index(kept);
                path[kept] = key;
                kept += 1;
            }
            earlier => {
                for &cut in &path[earlier as usize + 1..kept] {
                    on_path[cut as usize] = NONE;
                }
                kept = earlier as usize + 1;
            }
        }
    }

    for &key in &path[..kept] {
        on_path[key as usize] = NONE;
    }
    path.truncate(kept);
}

impl<'a> Paths<'a> {
    pub(super) fn new(capture: &'a Capture, keys: &'a Keys<'a>, query: &'a Query) -> Self {
        Self {
            capture,
            keys,
            query,
            path: Vec::with_capacity(64),
            on_path: Vec::new(),
        }
    }

    pub(super) fn of(&mut self, stack: u32, task: u32, label: u32, leaf: u32) -> Option<&[u32]> {
        let path = &mut self.path;
        path.clear();

        for frame in self.capture.stack_frames(stack) {
            path.extend_from_slice(self.keys.frame(frame));
        }

        let needs_filter = match self.query.look {
            Look::Native => self.keys.has_interpreted(),
            Look::Tasks => self.keys.has_dispatch() || self.keys.has_wrapper(),
            Look::Code => {
                self.keys.has_dispatch() || self.keys.has_wrapper() || self.keys.has_interpreted()
            }
        };
        if needs_filter {
            filter_callee_to_caller(
                self.query.look,
                path,
                |key| FrameMeta {
                    interpreted: self.keys.interpreted(key),
                    role: self.keys.role(key),
                },
                |key| self.keys.task(key),
            );
        }

        if self.query.invert {
            if leaf != NONE {
                path.insert(0, leaf);
            }
        } else {
            path.reverse();
            if leaf != NONE {
                path.push(leaf);
            }
        }

        for transform in &self.query.transforms {
            match transform {
                Transform::Focus(keys) => {
                    let first = path.iter().position(|candidate| keys.contains(candidate))?;
                    path.drain(..first);
                }
                Transform::Merge(key) => path.retain(|candidate| candidate != key),
                Transform::Drop(key) => {
                    if path.contains(key) {
                        return None;
                    }
                }
                Transform::CollapseRecursion(keys) => {
                    let mut previous = false;
                    path.retain(|candidate| {
                        let matched = keys.contains(candidate);
                        let repeat = matched && previous;
                        previous = matched;
                        !repeat
                    });
                }
                Transform::CollapseCycles => {
                    if self.query.invert {
                        path.reverse();
                    }
                    erase_cycles(path, &mut self.on_path, self.keys.count());
                    if self.query.invert {
                        path.reverse();
                    }
                }
            }
        }

        let groups = [
            self.query.by_task.then(|| self.keys.group(task)),
            (label != NONE).then_some(label),
        ];

        for group in groups.into_iter().flatten() {
            if self.query.invert {
                path.push(group);
            } else {
                path.insert(0, group);
            }
        }

        Some(path)
    }
}

#[expect(
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "nodes index the columns built beside them, and fast-path prefix memoization keeps hot loops inline"
)]
#[must_use]
pub fn aggregate(capture: &Capture, keys: &Keys<'_>, query: &Query) -> CallTree {
    const UNRESOLVED: u32 = u32::MAX - 1;
    let _span = crate::span!("analysis aggregate");
    let selected = select(capture, keys, query);

    let est_nodes = selected
        .len()
        .saturating_mul(2)
        .min(capture.stacks.len().saturating_mul(2).max(64));
    let mut key = Vec::with_capacity(est_nodes);
    let mut parent = Vec::with_capacity(est_nodes);
    let mut own = Vec::with_capacity(est_nodes);
    let mut children: HashMap<(u32, u32), u32> =
        HashMap::with_capacity_and_hasher(est_nodes, foldhash::fast::RandomState::default());
    let mut tree = CallTree::default();

    let simple_query = query.transforms.is_empty()
        && !query.invert
        && !query.by_task
        && query.by_label.is_none()
        && !query.calls
        && capture.stacks.len() < UNRESOLVED as usize;
    let no_task_rewrites = !keys.has_dispatch() && !keys.has_wrapper();
    let prefix_mode = if simple_query {
        match query.look {
            Look::Native => 1,
            Look::Tasks if no_task_rewrites => 2,
            Look::Code if no_task_rewrites => 3,
            _ => 0,
        }
    } else {
        0_u8
    };

    if prefix_mode != 0 {
        let mut stack_to_node = vec![UNRESOLVED; capture.stacks.len()];
        let mut stack_has_interp = if prefix_mode == 3 && keys.has_interpreted() {
            vec![0_u8; capture.stacks.len()]
        } else {
            Vec::new()
        };
        let has_vm_role = keys.has_interpreter();
        let has_script_frames = keys.has_interpreted();
        let mut chain: Vec<u32> = Vec::with_capacity(64);
        for group in &selected {
            tree.weight += group.weight;
            tree.samples += u64::from(group.count);
            let mut s = group.stack;
            chain.clear();
            while s != NONE && stack_to_node[s as usize] == UNRESOLVED {
                chain.push(s);
                s = capture.stacks.parent[s as usize];
            }
            let mut node = if s == NONE {
                NONE
            } else {
                stack_to_node[s as usize]
            };
            let mut seen_interp = if !stack_has_interp.is_empty() && s != NONE {
                stack_has_interp[s as usize] != 0
            } else {
                false
            };
            for &st in chain.iter().rev() {
                let frame = capture.stacks.frame[st as usize];
                for &step in keys.frame(frame).iter().rev() {
                    match prefix_mode {
                        1 => {
                            if has_script_frames && keys.interpreted(step) {
                                continue;
                            }
                        }
                        2 => {}
                        _ => {
                            if has_script_frames {
                                if !seen_interp && keys.interpreted(step) {
                                    seen_interp = true;
                                    node = NONE;
                                }
                                if seen_interp
                                    && has_vm_role
                                    && keys.role(step) == CodeRole::Interpreter
                                {
                                    continue;
                                }
                            }
                        }
                    }
                    node = *children.entry((node, step)).or_insert_with(|| {
                        key.push(step);
                        parent.push(node);
                        own.push(0);
                        index(key.len() - 1)
                    });
                }
                stack_to_node[st as usize] = node;
                if !stack_has_interp.is_empty() {
                    stack_has_interp[st as usize] = u8::from(seen_interp);
                }
            }
            if node != NONE {
                own[node as usize] += group.weight;
            }
        }
    } else {
        let mut paths = Paths::new(capture, keys, query);
        for group in &selected {
            let Some(path) = paths.of(group.stack, group.task, group.label, group.leaf) else {
                continue;
            };

            let (weight, count) = (group.weight, group.count);
            tree.weight += weight;
            tree.samples += u64::from(count);
            let mut node = NONE;
            for &step in path {
                node = *children.entry((node, step)).or_insert_with(|| {
                    key.push(step);
                    parent.push(node);
                    own.push(0);
                    index(key.len() - 1)
                });
            }

            if node != NONE {
                own[node as usize] += weight;
            }
        }
    }

    let n = key.len();
    if n == 0 {
        return tree;
    }

    let mut total = own.clone();
    let mut child_count = vec![0_u32; n];
    let mut root_count = 0_usize;

    for node in (0..n).rev() {
        let caller = parent[node];
        if caller == NONE {
            root_count += 1;
        } else {
            total[caller as usize] += total[node];
            child_count[caller as usize] += 1;
        }
    }

    // Flat CSR adjacency table avoids allocating a separate `Vec<u32>` per trie node.
    let mut child_off = Vec::with_capacity(n + 1);
    let mut acc = 0_u32;
    for &c in &child_count {
        child_off.push(acc);
        acc += c;
    }
    child_off.push(acc);
    let mut child_cursor = child_off[..n].to_vec();
    let mut child_list = vec![0_u32; acc as usize];
    let mut roots = Vec::with_capacity(root_count);

    for (node, &caller) in parent.iter().enumerate() {
        if caller == NONE {
            roots.push(index(node));
        } else {
            let slot = &mut child_cursor[caller as usize];
            child_list[*slot as usize] = index(node);
            *slot += 1;
        }
    }

    let largest_first = |nodes: &mut [u32]| {
        if nodes.len() > 1 {
            nodes.sort_unstable_by(|a, b| {
                total[*b as usize]
                    .cmp(&total[*a as usize])
                    .then(key[*a as usize].cmp(&key[*b as usize]))
            });
        }
    };

    largest_first(&mut roots);
    for node in 0..n {
        let start = child_off[node] as usize;
        let end = child_off[node + 1] as usize;
        if end - start > 1 {
            largest_first(&mut child_list[start..end]);
        }
    }

    tree.key.reserve_exact(n);
    tree.parent.reserve_exact(n);
    tree.depth.reserve_exact(n);
    tree.own.reserve_exact(n);
    tree.total.reserve_exact(n);
    tree.end.reserve_exact(n);

    let mut placed = vec![NONE; n];
    let mut pending: Vec<(u32, u32)> = Vec::with_capacity(roots.len().max(64));
    pending.extend(roots.iter().rev().map(|&root| (root, 0)));

    while let Some((node, depth)) = pending.pop() {
        let position = index(tree.key.len());
        placed[node as usize] = position;
        tree.key.push(key[node as usize]);
        tree.parent.push(match parent[node as usize] {
            NONE => NONE,
            caller => placed[caller as usize],
        });
        tree.depth.push(depth);
        tree.own.push(own[node as usize]);
        tree.total.push(total[node as usize]);
        tree.end.push(position + 1);
        let start = child_off[node as usize] as usize;
        let end = child_off[node as usize + 1] as usize;
        pending.extend(
            child_list[start..end]
                .iter()
                .rev()
                .map(|&kid| (kid, depth + 1)),
        );
    }

    for position in (0..tree.len()).rev() {
        let caller = tree.parent[position];
        if caller != NONE {
            let end = tree.end[position];
            let caller_end = &mut tree.end[caller as usize];
            *caller_end = (*caller_end).max(end);
        }
    }

    if cfg!(debug_assertions) {
        tree.check_invariants();
    }

    tree
}

pub(super) use super::lanes::bucket_index;
pub use super::lanes::{
    Costs, Lanes, OffCpuLane, density, density_lanes, functions, off_cpu, off_cpu_lanes,
};
