//! Structural diffing of two `CallTree`s or `Costs` tables across captures.
//!
//! Because two captures have independent `Keys` tables, nodes are matched by
//! formatted name rather than raw key ID, and each output row records which
//! `Side` owns its `key`.

use std::collections::VecDeque;

use foldhash::HashMap;

use super::{CallTree, Costs, Keys, index};
use crate::capture::records::NONE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Current,

    Base,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiffTree {
    pub key: Vec<u32>,
    pub side: Vec<Side>,
    pub parent: Vec<u32>,
    pub depth: Vec<u32>,
    pub end: Vec<u32>,
    pub own: Vec<u64>,
    pub total: Vec<u64>,
    pub base_own: Vec<u64>,
    pub base_total: Vec<u64>,
}

impl DiffTree {
    #[must_use]
    pub const fn len(&self) -> usize {
        self.key.len()
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.key.is_empty()
    }
}

#[expect(
    clippy::indexing_slicing,
    reason = "`aggregate` lays a tree out with each node's subtree ending within it"
)]
fn children(tree: &CallTree, node: u32) -> Vec<u32> {
    let (mut at, end) = match node {
        NONE => (0, index(tree.len())),
        node => (node + 1, tree.end[node as usize]),
    };

    let mut found = Vec::new();
    while at < end {
        found.push(at);
        at = tree.end[at as usize];
    }

    found
}

struct Pair {
    key: u32,
    side: Side,
    current: Option<u32>,
    base: Option<u32>,
    parent: u32,
    depth: u32,
}

#[must_use]
#[expect(
    clippy::indexing_slicing,
    reason = "a pair's nodes are of the trees `pairs` read, and a merged node's parent precedes it"
)]
pub fn diff_trees(current: (&Keys<'_>, &CallTree), base: (&Keys<'_>, &CallTree)) -> DiffTree {
    let mut names = Names::new(current.0.count(), base.0.count());
    let mut out = DiffTree::default();
    let est = current.1.len().max(base.1.len());
    out.key.reserve(est);
    out.side.reserve(est);
    out.parent.reserve(est);
    out.depth.reserve(est);
    out.end.reserve(est);
    out.own.reserve(est);
    out.total.reserve(est);
    out.base_own.reserve(est);
    out.base_total.reserve(est);
    let mut pending = pairs(&mut names, current, base, (Some(NONE), Some(NONE)), NONE, 0);
    pending.reverse();

    while let Some(pair) = pending.pop() {
        let node = index(out.len());
        let weights = |tree: &CallTree, at: Option<u32>| {
            at.map_or((0, 0), |at| {
                (tree.own[at as usize], tree.total[at as usize])
            })
        };

        let (own, total) = weights(current.1, pair.current);
        let (base_own, base_total) = weights(base.1, pair.base);
        out.key.push(pair.key);
        out.side.push(pair.side);
        out.parent.push(pair.parent);
        out.depth.push(pair.depth);
        out.end.push(node + 1);
        out.own.push(own);
        out.total.push(total);
        out.base_own.push(base_own);
        out.base_total.push(base_total);

        let mut next = pairs(
            &mut names,
            current,
            base,
            (pair.current, pair.base),
            node,
            pair.depth + 1,
        );
        next.reverse();
        pending.extend(next);
    }

    for node in (0..out.len()).rev() {
        let parent = out.parent[node];
        if parent != NONE {
            out.end[parent as usize] = out.end[parent as usize].max(out.end[node]);
        }
    }

    out
}

#[expect(
    clippy::indexing_slicing,
    reason = "`children` gives nodes of each tree, and `pair` positions within `theirs`"
)]
fn pairs(
    names: &mut Names,
    current: (&Keys<'_>, &CallTree),
    base: (&Keys<'_>, &CallTree),
    nodes: (Option<u32>, Option<u32>),
    parent: u32,
    depth: u32,
) -> Vec<Pair> {
    let ours = nodes
        .0
        .map(|node| children(current.1, node))
        .unwrap_or_default();
    let theirs = nodes
        .1
        .map(|node| children(base.1, node))
        .unwrap_or_default();

    if theirs.is_empty() {
        return ours
            .into_iter()
            .map(|node| Pair {
                key: current.1.key[node as usize],
                side: Side::Current,
                current: Some(node),
                base: None,
                parent,
                depth,
            })
            .collect();
    }
    if ours.is_empty() {
        return theirs
            .into_iter()
            .map(|node| Pair {
                key: base.1.key[node as usize],
                side: Side::Base,
                current: None,
                base: Some(node),
                parent,
                depth,
            })
            .collect();
    }

    for &node in &ours {
        names.ensure(Side::Current, current, node);
    }
    for &node in &theirs {
        names.ensure(Side::Base, base, node);
    }
    let our_refs: Vec<PairKey<'_>> = ours
        .iter()
        .map(|&node| names.get(Side::Current, current.1.key[node as usize]))
        .collect();
    let their_refs: Vec<PairKey<'_>> = theirs
        .iter()
        .map(|&node| names.get(Side::Base, base.1.key[node as usize]))
        .collect();
    let (matched, taken) = pair_refs(&our_refs, &their_refs);

    let mut paired = Vec::with_capacity(ours.len() + theirs.len());
    for (&node, matched) in ours.iter().zip(matched) {
        paired.push(Pair {
            key: current.1.key[node as usize],
            side: Side::Current,
            current: Some(node),
            base: matched.map(|matched| theirs[matched]),
            parent,
            depth,
        });
    }

    paired.extend(
        theirs
            .into_iter()
            .zip(taken)
            .filter(|(_, taken)| !taken)
            .map(|(node, _)| Pair {
                key: base.1.key[node as usize],
                side: Side::Base,
                current: None,
                base: Some(node),
                parent,
                depth,
            }),
    );
    paired
}

#[derive(Clone, Copy)]
struct PairKey<'a> {
    name: &'a str,
    qualified: &'a str,
    file: Option<&'a str>,
}

struct OwnedPairKey {
    name: String,
    qualified: String,
    file: Option<String>,
}

impl OwnedPairKey {
    fn as_ref(&self) -> PairKey<'_> {
        PairKey {
            name: self.name.as_str(),
            qualified: self.qualified.as_str(),
            file: self.file.as_deref(),
        }
    }
}

struct Names {
    current: Vec<Option<OwnedPairKey>>,
    base: Vec<Option<OwnedPairKey>>,
}

impl Names {
    fn new(current_keys: usize, base_keys: usize) -> Self {
        Self {
            current: (0..current_keys).map(|_| None).collect(),
            base: (0..base_keys).map(|_| None).collect(),
        }
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "`children` gives nodes of the tree whose keys are below `keys.count()`"
    )]
    fn ensure(&mut self, side: Side, (keys, tree): (&Keys<'_>, &CallTree), node: u32) {
        let key = tree.key[node as usize] as usize;
        let slot = match side {
            Side::Current => &mut self.current[key],
            Side::Base => &mut self.base[key],
        };
        if slot.is_none() {
            let k = tree.key[node as usize];
            *slot = Some(OwnedPairKey {
                name: keys.name(k),
                qualified: keys.qualified(k),
                file: keys.location(k).map(|(file, _)| file.to_owned()),
            });
        }
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "`ensure` populated this key slot before `get`"
    )]
    fn get(&self, side: Side, key: u32) -> PairKey<'_> {
        let entry = match side {
            Side::Current => self.current[key as usize].as_ref(),
            Side::Base => self.base[key as usize].as_ref(),
        };
        entry.map_or(
            PairKey {
                name: "",
                qualified: "",
                file: None,
            },
            OwnedPairKey::as_ref,
        )
    }
}

/// Matches in three passes:
/// 1. Exact `qualified` (`name [module, file:line]`).
/// 2. `(name, file)` so renamed binaries and shifted line numbers still pair
///    within the same source file.
/// 3. Bare `name`, only when at least one side lacks a source file—never
///    cross-pairing two homonymous functions known to live in different files.
fn pair_refs<'a>(ours: &[PairKey<'a>], theirs: &[PairKey<'a>]) -> (Vec<Option<usize>>, Vec<bool>) {
    let mut taken = vec![false; theirs.len()];
    let mut matched = vec![None; ours.len()];

    #[expect(
        clippy::indexing_slicing,
        reason = "`left` holds positions within `theirs`, which `taken` has an entry for each of"
    )]
    {
        // Pass 1: exact qualified match.
        let mut by_qualified: HashMap<&str, VecDeque<usize>> =
            HashMap::with_capacity_and_hasher(theirs.len(), foldhash::fast::RandomState::default());
        for (at, their) in theirs.iter().enumerate() {
            by_qualified
                .entry(their.qualified)
                .or_default()
                .push_back(at);
        }
        for (slot, our) in matched.iter_mut().zip(ours) {
            if let Some(at) = by_qualified
                .get_mut(our.qualified)
                .and_then(VecDeque::pop_front)
            {
                *slot = Some(at);
                taken[at] = true;
            }
        }

        // Pass 2: same `(name, file)` when both sides know their source file.
        let mut by_file: HashMap<(&str, &str), VecDeque<usize>> =
            HashMap::with_capacity_and_hasher(theirs.len(), foldhash::fast::RandomState::default());
        for (at, their) in theirs.iter().enumerate() {
            if !taken[at]
                && let Some(file) = their.file
            {
                by_file.entry((their.name, file)).or_default().push_back(at);
            }
        }
        for (slot, our) in matched.iter_mut().zip(ours) {
            if slot.is_none()
                && let Some(file) = our.file
                && let Some(at) = by_file
                    .get_mut(&(our.name, file))
                    .and_then(VecDeque::pop_front)
            {
                *slot = Some(at);
                taken[at] = true;
            }
        }

        // Pass 3: bare `name` only when at least one side has no source file.
        let mut no_file: HashMap<&str, VecDeque<usize>> =
            HashMap::with_capacity_and_hasher(theirs.len(), foldhash::fast::RandomState::default());
        let mut with_file: HashMap<&str, VecDeque<usize>> =
            HashMap::with_capacity_and_hasher(theirs.len(), foldhash::fast::RandomState::default());
        for (at, their) in theirs.iter().enumerate() {
            if taken[at] {
                continue;
            }
            if their.file.is_some() {
                with_file.entry(their.name).or_default().push_back(at);
            } else {
                no_file.entry(their.name).or_default().push_back(at);
            }
        }
        for (slot, our) in matched.iter_mut().zip(ours) {
            if slot.is_some() {
                continue;
            }
            let picked = no_file
                .get_mut(our.name)
                .and_then(VecDeque::pop_front)
                .or_else(|| {
                    our.file
                        .is_none()
                        .then(|| with_file.get_mut(our.name).and_then(VecDeque::pop_front))
                        .flatten()
                });
            if let Some(at) = picked {
                *slot = Some(at);
                taken[at] = true;
            }
        }
    }

    (matched, taken)
}

fn pair(ours: &[OwnedPairKey], theirs: &[OwnedPairKey]) -> (Vec<Option<usize>>, Vec<bool>) {
    let our_refs: Vec<PairKey<'_>> = ours.iter().map(OwnedPairKey::as_ref).collect();
    let their_refs: Vec<PairKey<'_>> = theirs.iter().map(OwnedPairKey::as_ref).collect();
    pair_refs(&our_refs, &their_refs)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffCost {
    pub key: u32,
    pub side: Side,
    pub own: u64,
    pub total: u64,
    pub base_own: u64,
    pub base_total: u64,
}

#[must_use]
pub fn diff_costs(current: (&Keys<'_>, &Costs), base: (&Keys<'_>, &Costs)) -> Vec<DiffCost> {
    let named = |(keys, costs): (&Keys<'_>, &Costs)| -> Vec<OwnedPairKey> {
        costs
            .rows
            .iter()
            .map(|cost| OwnedPairKey {
                name: keys.name(cost.key),
                qualified: keys.qualified(cost.key),
                file: keys.location(cost.key).map(|(file, _)| file.to_owned()),
            })
            .collect()
    };
    let (matched, taken) = pair(&named(current), &named(base));

    let mut rows = Vec::with_capacity(current.1.rows.len() + base.1.rows.len());
    for (cost, matched) in current.1.rows.iter().zip(matched) {
        #[expect(
            clippy::indexing_slicing,
            reason = "`pair` gives positions within the base's rows"
        )]
        let matched = matched.map(|row| base.1.rows[row]);
        rows.push(DiffCost {
            key: cost.key,
            side: Side::Current,
            own: cost.own,
            total: cost.total,
            base_own: matched.map_or(0, |cost| cost.own),
            base_total: matched.map_or(0, |cost| cost.total),
        });
    }

    let left = base.1.rows.iter().zip(taken).filter(|(_, taken)| !taken);
    rows.extend(left.map(|(&cost, _)| DiffCost {
        key: cost.key,
        side: Side::Base,
        own: 0,
        total: 0,
        base_own: cost.own,
        base_total: cost.total,
    }));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::{Granularity, Query};
    use crate::capture::builder::LineInput;
    use crate::capture::records::{FrameKind, NONE};
    use crate::capture::{Capture, CaptureBuilder};
    use microscope_primitives::model::{Pid, Tid};

    #[test]
    fn diff_pairs_by_file_across_renamed_binaries_and_never_cross_pairs_different_files() {
        let build = |binary: &str, entries: &[(&str, &str, u32, u64)]| -> Capture {
            let mut builder = CaptureBuilder::new();
            let module = builder.module(binary, None, [0; 16], 0);
            let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
            for (i, &(name, file, line_no, weight)) in (0_u32..).zip(entries) {
                let frame =
                    builder.frame(FrameKind::Native, module, 0x1000 + u64::from(i) * 0x100, 0);
                builder.symbolize(
                    frame,
                    module,
                    &[LineInput {
                        function: name,
                        file: Some(file),
                        line: line_no,
                        column: 0,
                        declared: Some((file, line_no)),
                        role: 0,
                    }],
                );
                let stack = builder.stack(&[frame]);
                builder.sample(thread, i64::from(i), weight, stack, NONE);
            }
            builder.finish()
        };

        let base = build(
            "/tmp/tb-main",
            &[
                ("put", "/repo/src/lsm/table_memory.zig", 576, 1350),
                ("pop", "/repo/src/lsm/table_memory.zig", 297, 1250),
                ("pop", "/repo/src/lsm/k_way_merge.zig", 300, 10),
            ],
        );
        let current = build(
            "/tmp/tb-all",
            &[
                ("put", "/repo/src/lsm/table_memory.zig", 788, 900),
                ("pop", "/repo/src/lsm/k_way_merge.zig", 303, 9),
            ],
        );

        let (keys, base_keys) = (
            Keys::new(&current, Granularity::Function),
            Keys::new(&base, Granularity::Function),
        );
        let query = Query::default();
        let rows = diff_costs(
            (&keys, &keys.functions(&query)),
            (&base_keys, &base_keys.functions(&query)),
        );

        let describe = |row: &DiffCost| {
            let owner = match row.side {
                Side::Current => &keys,
                Side::Base => &base_keys,
            };
            let file = owner.location(row.key).map(|(f, _)| f.to_owned());
            (owner.name(row.key), file, row.side, row.base_own, row.own)
        };
        let mut got: Vec<_> = rows.iter().map(describe).collect();
        got.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));

        assert_eq!(
            got,
            vec![
                (
                    "pop".to_owned(),
                    Some("/repo/src/lsm/k_way_merge.zig".to_owned()),
                    Side::Current,
                    10,
                    9,
                ),
                (
                    "pop".to_owned(),
                    Some("/repo/src/lsm/table_memory.zig".to_owned()),
                    Side::Base,
                    1250,
                    0,
                ),
                (
                    "put".to_owned(),
                    Some("/repo/src/lsm/table_memory.zig".to_owned()),
                    Side::Current,
                    1350,
                    900,
                ),
            ]
        );
    }
}
