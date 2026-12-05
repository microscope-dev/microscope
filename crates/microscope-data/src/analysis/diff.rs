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
    let our_refs: Vec<(&str, &str)> = ours
        .iter()
        .map(|&node| names.get(Side::Current, current.1.key[node as usize]))
        .collect();
    let their_refs: Vec<(&str, &str)> = theirs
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

struct Names {
    current: Vec<Option<(String, String)>>,
    base: Vec<Option<(String, String)>>,
}

impl Names {
    fn new(current_keys: usize, base_keys: usize) -> Self {
        Self {
            current: vec![None; current_keys],
            base: vec![None; base_keys],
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
            *slot = Some((keys.name(k), keys.qualified(k)));
        }
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "`ensure` populated this key slot before `get`"
    )]
    fn get(&self, side: Side, key: u32) -> (&str, &str) {
        let entry = match side {
            Side::Current => self.current[key as usize].as_ref(),
            Side::Base => self.base[key as usize].as_ref(),
        };
        entry.map_or(("", ""), |(n, q)| (n.as_str(), q.as_str()))
    }
}

/// Matches in two passes so module/file-qualified collisions stay accurate while
/// still pairing functions whose source path shifted between captures.
fn pair_refs<'a>(
    ours: &[(&'a str, &'a str)],
    theirs: &[(&'a str, &'a str)],
) -> (Vec<Option<usize>>, Vec<bool>) {
    let mut taken = vec![false; theirs.len()];
    #[expect(
        clippy::indexing_slicing,
        reason = "`left` holds positions within `theirs`, which `taken` has an entry for each of"
    )]
    let mut by = |matched: &mut [Option<usize>], name: fn(&(&'a str, &'a str)) -> &'a str| {
        let mut left: HashMap<&str, VecDeque<usize>> =
            HashMap::with_capacity_and_hasher(theirs.len(), foldhash::fast::RandomState::default());
        for (at, (theirs, _)) in
            (theirs.iter().zip(&taken).enumerate()).filter(|(_, (_, taken))| !**taken)
        {
            left.entry(name(theirs)).or_default().push_back(at);
        }

        for (matched, ours) in matched
            .iter_mut()
            .zip(ours)
            .filter(|(matched, _)| matched.is_none())
        {
            *matched = left.get_mut(name(ours)).and_then(VecDeque::pop_front);
            if let Some(at) = *matched {
                taken[at] = true;
            }
        }
    };

    let mut matched = vec![None; ours.len()];
    by(&mut matched, |(_, qualified)| qualified);
    by(&mut matched, |(name, _)| name);
    (matched, taken)
}

fn pair(ours: &[(String, String)], theirs: &[(String, String)]) -> (Vec<Option<usize>>, Vec<bool>) {
    let our_refs: Vec<(&str, &str)> = ours.iter().map(|(n, q)| (n.as_str(), q.as_str())).collect();
    let their_refs: Vec<(&str, &str)> = theirs
        .iter()
        .map(|(n, q)| (n.as_str(), q.as_str()))
        .collect();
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
    let named = |(keys, costs): (&Keys<'_>, &Costs)| -> Vec<(String, String)> {
        costs
            .rows
            .iter()
            .map(|cost| (keys.name(cost.key), keys.qualified(cost.key)))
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
