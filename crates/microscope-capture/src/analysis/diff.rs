//! Structural diffing of two `CallTree`s or `Costs` tables across captures.
//!
//! Because two captures have independent `Keys` tables, nodes are matched by
//! formatted name rather than raw key ID, and each output row records which
//! `Side` owns its `key`.

use std::collections::{BTreeMap, VecDeque};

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
    let roots = DiffRoots::from_keys(current.0, base.0);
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
    let mut pending = pairs(
        &mut names,
        &roots,
        current,
        base,
        (Some(NONE), Some(NONE)),
        NONE,
        0,
    );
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
            &roots,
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
    roots: &DiffRoots<'_>,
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
    let (matched, taken) = pair_refs(&our_refs, &their_refs, roots);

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

struct DiffRoots<'a> {
    current: Option<Vec<&'a str>>,
    base: Option<Vec<&'a str>>,
}

impl<'a> DiffRoots<'a> {
    fn from_keys(current: &'a Keys<'_>, base: &'a Keys<'_>) -> Self {
        let parse = |cwd: Option<&'a str>| {
            let comps = path_components(cwd?);
            (!comps.is_empty()).then_some(comps)
        };
        Self {
            current: parse(current.setting("cwd")),
            base: parse(base.setting("cwd")),
        }
    }
}

/// Returns `true` for absolute Unix, Windows, or `file://` paths.
fn is_absolute_path(path: &str) -> bool {
    let trimmed = path.strip_prefix("file://").unwrap_or(path);
    trimmed.starts_with('/')
        || trimmed.starts_with('\\')
        || matches!(
            trimmed.as_bytes(),
            [b'A'..=b'Z' | b'a'..=b'z', b':', b'/' | b'\\', ..]
        )
}

/// Splits a source path (or `file://` URL) into normalized path components,
/// omitting empty segments and `.` and collapsing `..` where possible.
fn path_components(path: &str) -> Vec<&str> {
    let trimmed = path.strip_prefix("file://").unwrap_or(path);
    let mut comps = Vec::new();
    for part in trimmed.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                if comps.last().is_some_and(|&prev| prev != "..") {
                    comps.pop();
                } else {
                    comps.push(part);
                }
            }
            _ => comps.push(part),
        }
    }
    comps
}

/// A source path classified as either project-relative (relative to the
/// recording's `cwd`, or already relative) or an unrooted absolute path.
#[derive(Clone, PartialEq, Eq, Hash)]
enum NormalizedPath<'a> {
    Rooted(Vec<&'a str>),
    Absolute(Vec<&'a str>),
}

impl<'a> NormalizedPath<'a> {
    fn from_file(file: &'a str, cwd: Option<&[&str]>) -> Self {
        let comps = path_components(file);
        if !is_absolute_path(file) {
            return Self::Rooted(comps);
        }
        if let Some(root) = cwd
            && comps.len() > root.len()
            && comps.starts_with(root)
        {
            return Self::Rooted(comps[root.len()..].to_vec());
        }
        Self::Absolute(comps)
    }

    fn components(&self) -> &[&'a str] {
        match self {
            Self::Rooted(comps) | Self::Absolute(comps) => comps,
        }
    }

    const fn is_rooted(&self) -> bool {
        matches!(self, Self::Rooted(_))
    }
}

/// Returns the path slice starting immediately after the last `node_modules`
/// directory (e.g. `["pkg", "lib", "index.js"]` or `["@scope", "pkg", ...]`).
fn node_modules_tail<'a, 'b>(comps: &'b [&'a str]) -> Option<&'b [&'a str]> {
    let pos = comps.iter().rposition(|&part| part == "node_modules")?;
    let tail = comps.get(pos + 1..)?;
    (!tail.is_empty()).then_some(tail)
}

fn common_suffix_len(a: &[&str], b: &[&str]) -> usize {
    a.iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(left, right)| left == right)
        .count()
}

/// Returns the suffix match quality when pairing two normalized paths that did
/// not match exactly in Pass 2. Returns `None` when the two paths are known to
/// refer to distinct files and must not pair.
fn fallback_path_score(a: &NormalizedPath<'_>, b: &NormalizedPath<'_>) -> Option<usize> {
    // When both paths are already relative to their recording root (either
    // stripped by `cwd` or inherently relative), differing relative paths
    // always refer to distinct files (e.g. `x/util.cjs` vs `y/util.cjs`).
    if a.is_rooted() && b.is_rooted() {
        return None;
    }

    let a_comps = a.components();
    let b_comps = b.components();

    // Never cross-pair across different `node_modules/<pkg>/...` packages (or
    // between app code and a `node_modules` package).
    let a_nm = node_modules_tail(a_comps);
    let b_nm = node_modules_tail(b_comps);
    if a_nm.is_some() || b_nm.is_some() {
        return (a_nm == b_nm).then(|| a_nm.map_or(0, <[&str]>::len));
    }

    match (a, b) {
        // One recording has `cwd` and the other is an older capture without it:
        // require the absolute path to end with the full rooted relative path
        // of at least 2 components (`dir/file`).
        (NormalizedPath::Rooted(rel), NormalizedPath::Absolute(abs))
        | (NormalizedPath::Absolute(abs), NormalizedPath::Rooted(rel)) => {
            (rel.len() >= 2 && abs.ends_with(rel)).then_some(rel.len())
        }
        // Neither capture stored `cwd` (or both files live outside `cwd`):
        // require at least one matching parent directory + filename (`>= 2`).
        // Never pair on bare filename alone, which falsely merges distinct
        // sibling modules like `x/util.cjs` and `y/util.cjs`.
        (NormalizedPath::Absolute(left), NormalizedPath::Absolute(right)) => {
            let suffix = common_suffix_len(left, right);
            (suffix >= 2).then_some(suffix)
        }
        (NormalizedPath::Rooted(_), NormalizedPath::Rooted(_)) => None,
    }
}

type PathBuckets<'a> = BTreeMap<(&'a str, &'a str), Vec<(usize, NormalizedPath<'a>)>>;

/// Matches in four passes:
/// 1. Exact `qualified` (`name [module, file:line]`).
/// 2. Exact `(name, normalized_file)` after stripping each recording's `cwd`
///    root so two checkouts of the same project pair cleanly while distinct
///    subdirectories (`x/util.cjs` vs `y/util.cjs`) never collide.
/// 3. Fallback common-suffix matching for legacy/unrooted captures without
///    `cwd`, requiring at least one matching parent directory component and
///    refusing to cross-pair differing `node_modules/<pkg>/...` packages.
/// 4. Bare `name`, only when at least one side lacks a source file—never
///    cross-pairing two homonymous functions known to live in different files.
#[expect(
    clippy::too_many_lines,
    reason = "runs four ordered matching passes over the same matched/taken arrays"
)]
fn pair_refs<'a>(
    ours: &[PairKey<'a>],
    theirs: &[PairKey<'a>],
    roots: &DiffRoots<'_>,
) -> (Vec<Option<usize>>, Vec<bool>) {
    let mut taken = vec![false; theirs.len()];
    let mut matched = vec![None; ours.len()];

    let our_paths: Vec<Option<NormalizedPath<'a>>> = ours
        .iter()
        .map(|our| {
            our.file
                .map(|file| NormalizedPath::from_file(file, roots.current.as_deref()))
        })
        .collect();
    let their_paths: Vec<Option<NormalizedPath<'a>>> = theirs
        .iter()
        .map(|their| {
            their
                .file
                .map(|file| NormalizedPath::from_file(file, roots.base.as_deref()))
        })
        .collect();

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

        // Pass 2: exact `(name, normalized_file)` match (after stripping each
        // recording's `cwd` root when present).
        let mut by_file: HashMap<(&str, &NormalizedPath<'a>), VecDeque<usize>> =
            HashMap::with_capacity_and_hasher(theirs.len(), foldhash::fast::RandomState::default());
        for (at, (their, path)) in theirs.iter().zip(&their_paths).enumerate() {
            if !taken[at]
                && let Some(path) = path.as_ref()
            {
                by_file.entry((their.name, path)).or_default().push_back(at);
            }
        }
        for (idx, (our, path)) in ours.iter().zip(&our_paths).enumerate() {
            if matched[idx].is_none()
                && let Some(path) = path.as_ref()
                && let Some(at) = by_file
                    .get_mut(&(our.name, path))
                    .and_then(VecDeque::pop_front)
            {
                matched[idx] = Some(at);
                taken[at] = true;
            }
        }

        // Pass 2b: fallback suffix matching for unrooted/legacy captures.
        let mut our_buckets: PathBuckets<'a> = BTreeMap::new();
        for (idx, (our, path)) in ours.iter().zip(&our_paths).enumerate() {
            if matched[idx].is_none()
                && let Some(path) = path
                && let Some(&basename) = path.components().last()
            {
                our_buckets
                    .entry((our.name, basename))
                    .or_default()
                    .push((idx, path.clone()));
            }
        }

        if !our_buckets.is_empty() {
            let mut their_buckets: PathBuckets<'a> = BTreeMap::new();
            for (idx, (their, path)) in theirs.iter().zip(&their_paths).enumerate() {
                if !taken[idx]
                    && let Some(path) = path
                    && let Some(&basename) = path.components().last()
                    && our_buckets.contains_key(&(their.name, basename))
                {
                    their_buckets
                        .entry((their.name, basename))
                        .or_default()
                        .push((idx, path.clone()));
                }
            }

            for ((name, basename), our_list) in our_buckets {
                let Some(their_list) = their_buckets.get(&(name, basename)) else {
                    continue;
                };

                let mut candidates: Vec<(usize, usize, usize)> = Vec::new();
                for &(our_idx, ref our_path) in &our_list {
                    for &(their_idx, ref their_path) in their_list {
                        if let Some(score) = fallback_path_score(our_path, their_path) {
                            candidates.push((score, our_idx, their_idx));
                        }
                    }
                }
                candidates.sort_by_key(|&(score, our_idx, their_idx)| {
                    (std::cmp::Reverse(score), our_idx, their_idx)
                });
                for (_, our_idx, their_idx) in candidates {
                    if matched[our_idx].is_none() && !taken[their_idx] {
                        matched[our_idx] = Some(their_idx);
                        taken[their_idx] = true;
                    }
                }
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

fn pair(
    ours: &[OwnedPairKey],
    theirs: &[OwnedPairKey],
    roots: &DiffRoots<'_>,
) -> (Vec<Option<usize>>, Vec<bool>) {
    let our_refs: Vec<PairKey<'_>> = ours.iter().map(OwnedPairKey::as_ref).collect();
    let their_refs: Vec<PairKey<'_>> = theirs.iter().map(OwnedPairKey::as_ref).collect();
    pair_refs(&our_refs, &their_refs, roots)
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
    let roots = DiffRoots::from_keys(current.0, base.0);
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
    let (matched, taken) = pair(&named(current), &named(base), &roots);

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

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "covers two-checkout cwd stripping, legacy suffix fallback, node_modules package boundaries, and sibling-subdir non-collision"
    )]
    fn diff_pairs_across_two_checkout_roots_and_never_cross_pairs_subdirs_or_packages() {
        let build = |cwd: Option<&str>, entries: &[(&str, &str, u32, u64)]| -> Capture {
            let mut builder = CaptureBuilder::new();
            if let Some(dir) = cwd {
                builder.setting("cwd", dir);
            }
            let module = builder.module("/usr/bin/node", None, [0; 16], 0);
            let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
            for (i, &(name, file, line_no, weight)) in (0_u32..).zip(entries) {
                let frame =
                    builder.frame(FrameKind::Native, module, 0x2000 + u64::from(i) * 0x100, 0);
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

        // 1. Two checkouts with `cwd` recorded: root-stripped relative paths match
        //    even for top-level scripts (`x.cjs`), while distinct subdirs (`x/util.cjs`
        //    vs `y/util.cjs`) and distinct `node_modules` packages (`p` vs `q`) do NOT pair.
        let base = build(
            Some("/repo-a"),
            &[
                ("hot", "/repo-a/src/foo.cjs", 10, 500),
                ("helper", "/repo-a/src/util.cjs", 5, 100),
                ("helper", "/repo-a/test/util.cjs", 5, 200),
                ("run", "/repo-a/x.cjs", 3, 400),
                ("render", "file:///repo-a/src/render.mjs", 8, 250),
                ("setup", "/repo-a/src/a/mod.rs", 12, 300),
                ("init", "a/mod.rs", 1, 150),
                ("handler", "/repo-a/src/alpha/index.js", 4, 180),
                ("same", "/shared/exact.cjs", 20, 600),
                ("pkg_same", "/repo-a/node_modules/p/lib/index.js", 9, 70),
                ("pkg_diff", "/repo-a/node_modules/p/lib/index.js", 11, 80),
            ],
        );
        let current = build(
            Some("/repo-b"),
            &[
                ("hot", "/repo-b/src/foo.cjs", 14, 350),
                ("helper", "/repo-b/src/util.cjs", 6, 110),
                ("helper", "/repo-b/test/util.cjs", 6, 220),
                ("run", "/repo-b/x.cjs", 3, 410),
                ("render", "file:///repo-b/src/render.mjs", 9, 260),
                ("setup", "/repo-b/src/a/mod.rs", 15, 310),
                ("init", "b/mod.rs", 1, 160),
                ("handler", "/repo-b/src/beta/index.js", 4, 190),
                ("same", "/shared/exact.cjs", 25, 620),
                ("pkg_same", "/repo-b/node_modules/p/lib/index.js", 12, 75),
                ("pkg_diff", "/repo-b/node_modules/q/lib/index.js", 11, 85),
            ],
        );

        let describe_diff = |cur: &Capture, prev: &Capture| {
            let (keys, base_keys) = (
                Keys::new(cur, Granularity::Function),
                Keys::new(prev, Granularity::Function),
            );
            let query = Query::default();
            let rows = diff_costs(
                (&keys, &keys.functions(&query)),
                (&base_keys, &base_keys.functions(&query)),
            );
            let mut got: Vec<_> = rows
                .iter()
                .map(|row| {
                    let owner = match row.side {
                        Side::Current => &keys,
                        Side::Base => &base_keys,
                    };
                    let file = owner.location(row.key).map(|(f, _)| f.to_owned());
                    (owner.name(row.key), file, row.side, row.base_own, row.own)
                })
                .collect();
            got.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
            got
        };

        assert_eq!(
            describe_diff(&current, &base),
            vec![
                (
                    "handler".to_owned(),
                    Some("/repo-a/src/alpha/index.js".to_owned()),
                    Side::Base,
                    180,
                    0,
                ),
                (
                    "handler".to_owned(),
                    Some("/repo-b/src/beta/index.js".to_owned()),
                    Side::Current,
                    0,
                    190,
                ),
                (
                    "helper".to_owned(),
                    Some("/repo-b/src/util.cjs".to_owned()),
                    Side::Current,
                    100,
                    110,
                ),
                (
                    "helper".to_owned(),
                    Some("/repo-b/test/util.cjs".to_owned()),
                    Side::Current,
                    200,
                    220,
                ),
                (
                    "hot".to_owned(),
                    Some("/repo-b/src/foo.cjs".to_owned()),
                    Side::Current,
                    500,
                    350,
                ),
                (
                    "init".to_owned(),
                    Some("a/mod.rs".to_owned()),
                    Side::Base,
                    150,
                    0,
                ),
                (
                    "init".to_owned(),
                    Some("b/mod.rs".to_owned()),
                    Side::Current,
                    0,
                    160,
                ),
                (
                    "pkg_diff".to_owned(),
                    Some("/repo-a/node_modules/p/lib/index.js".to_owned()),
                    Side::Base,
                    80,
                    0,
                ),
                (
                    "pkg_diff".to_owned(),
                    Some("/repo-b/node_modules/q/lib/index.js".to_owned()),
                    Side::Current,
                    0,
                    85,
                ),
                (
                    "pkg_same".to_owned(),
                    Some("/repo-b/node_modules/p/lib/index.js".to_owned()),
                    Side::Current,
                    70,
                    75,
                ),
                (
                    "render".to_owned(),
                    Some("file:///repo-b/src/render.mjs".to_owned()),
                    Side::Current,
                    250,
                    260,
                ),
                (
                    "run".to_owned(),
                    Some("/repo-b/x.cjs".to_owned()),
                    Side::Current,
                    400,
                    410,
                ),
                (
                    "same".to_owned(),
                    Some("/shared/exact.cjs".to_owned()),
                    Side::Current,
                    600,
                    620,
                ),
                (
                    "setup".to_owned(),
                    Some("/repo-b/src/a/mod.rs".to_owned()),
                    Side::Current,
                    300,
                    310,
                ),
            ]
        );

        // 2. Same project (`x/util.cjs` vs `y/util.cjs`) and differing `node_modules`
        //    packages MUST stay gone/new BOTH with `cwd` and without `cwd` (legacy captures).
        for cwd in [Some("/app"), None] {
            let before = build(
                cwd,
                &[
                    ("work", "/app/x/util.cjs", 1, 500),
                    ("rel_work", "x/util.cjs", 1, 200),
                    ("lib_fn", "/app/node_modules/p/lib/index.js", 2, 300),
                    ("scoped_fn", "/app/node_modules/@org/p/lib/index.js", 2, 100),
                ],
            );
            let after = build(
                cwd,
                &[
                    ("work", "/app/y/util.cjs", 1, 510),
                    ("rel_work", "y/util.cjs", 1, 210),
                    ("lib_fn", "/app/node_modules/q/lib/index.js", 2, 310),
                    ("scoped_fn", "/app/node_modules/@org/q/lib/index.js", 2, 110),
                ],
            );
            let got = describe_diff(&after, &before);
            assert_eq!(
                got.len(),
                8,
                "cwd={cwd:?}: none of x/util vs y/util or node_modules p vs q may pair: {got:?}"
            );
            assert!(
                got.iter().all(|r| r.3 == 0 || r.4 == 0),
                "cwd={cwd:?}: every row must be gone or new: {got:?}"
            );
        }

        // 3. Legacy captures without `cwd`: same `node_modules` package and shared parent
        //    dir (`src/foo.cjs`) still pair across checkouts.
        let legacy_base = build(
            None,
            &[
                ("hot", "/repo-a/src/foo.cjs", 10, 500),
                ("pkg_same", "/repo-a/node_modules/p/lib/index.js", 9, 70),
            ],
        );
        let legacy_cur = build(
            None,
            &[
                ("hot", "/repo-b/src/foo.cjs", 14, 350),
                ("pkg_same", "/repo-b/node_modules/p/lib/index.js", 12, 75),
            ],
        );
        assert_eq!(
            describe_diff(&legacy_cur, &legacy_base),
            vec![
                (
                    "hot".to_owned(),
                    Some("/repo-b/src/foo.cjs".to_owned()),
                    Side::Current,
                    500,
                    350,
                ),
                (
                    "pkg_same".to_owned(),
                    Some("/repo-b/node_modules/p/lib/index.js".to_owned()),
                    Side::Current,
                    70,
                    75,
                ),
            ]
        );

        // 4. Also verify `diff_trees` uses the same `cwd`-aware pairing.
        let (keys, base_keys) = (
            Keys::new(&current, Granularity::Function),
            Keys::new(&base, Granularity::Function),
        );
        let query = Query::default();
        let tree = diff_trees(
            (&keys, &keys.aggregate(&query)),
            (&base_keys, &base_keys.aggregate(&query)),
        );
        let run_nodes: Vec<_> = (0..tree.len())
            .filter(|&i| {
                let owner = match tree.side[i] {
                    Side::Current => &keys,
                    Side::Base => &base_keys,
                };
                owner.name(tree.key[i]) == "run"
            })
            .map(|i| (tree.base_own[i], tree.own[i]))
            .collect();
        assert_eq!(run_nodes, vec![(400, 410)]);
    }
}
