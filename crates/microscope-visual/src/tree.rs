//! Profile tree layout and columnar projection for `profile` views.
//!
//! Handles differential baseline alignment, recursion-aware function rankings,
//! and columnar `HostValue::Table` slices for `flame`, `differential`, `tree`,
//! `functions`, and `comparison`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{Column, ColumnData, Error, HostValue, Table};

pub const LEVEL_HEIGHT: f64 = 22.0;
pub const MAX_FRAMES: usize = 48_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProfileFrame {
    pub key: String,
    pub name: String,
    pub parent: Option<usize>,
    pub depth: usize,
    #[serde(rename = "self")]
    pub self_weight: f64,
    pub inclusive: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProfileFunction {
    pub index: isize,
    pub name: String,
    #[serde(rename = "self")]
    pub self_weight: f64,
    pub inclusive: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProfileTree {
    pub frames: Vec<ProfileFrame>,
    pub unit: String,
    #[serde(default, rename = "fromNs", skip_serializing_if = "Option::is_none")]
    pub from_ns: Option<String>,
    #[serde(default, rename = "toNs", skip_serializing_if = "Option::is_none")]
    pub to_ns: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub functions: Option<Vec<ProfileFunction>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ProfileTotals {
    pub current: f64,
    pub baseline: Option<f64>,
}

impl ProfileTotals {
    #[must_use]
    pub fn to_host_value(self) -> HostValue {
        HostValue::Record(vec![
            ("current".to_owned(), HostValue::Num(self.current)),
            (
                "baseline".to_owned(),
                self.baseline.map_or(HostValue::Null, HostValue::Num),
            ),
        ])
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileMark {
    Flame,
    Differential,
    Tree,
    Functions,
    Comparison,
}

impl ProfileMark {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Flame => "flame",
            Self::Differential => "differential",
            Self::Tree => "tree",
            Self::Functions => "functions",
            Self::Comparison => "comparison",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "flame" => Some(Self::Flame),
            "differential" => Some(Self::Differential),
            "tree" => Some(Self::Tree),
            "functions" => Some(Self::Functions),
            "comparison" => Some(Self::Comparison),
            _ => None,
        }
    }
}

/// Output of [`tree_slice`], ready to feed into the `profile` WASM visualizer
/// as a columnar `HostValue::Table`.
#[derive(Clone, Debug, PartialEq)]
pub struct TreeSlice {
    pub indices: Vec<isize>,
    pub rows: Table,
    pub peak_delta: Option<f64>,
    pub profile: ProfileTotals,
    pub unit: String,
    pub top: f64,
    pub step: f64,
    pub total: f64,
}

struct TreeLayout {
    levels: Vec<Vec<usize>>,
    start: Vec<f64>,
    weight: Vec<f64>,
    total: f64,
}

struct FunctionCost {
    index: isize,
    name: String,
    self_weight: f64,
    inclusive: f64,
    baseline: f64,
}

/// JavaScript `Math.round(x)`: rounds halves toward `+infinity`.
fn js_round(v: f64) -> f64 {
    (v + 0.5).floor()
}

fn compute_totals(frames: &[ProfileFrame]) -> ProfileTotals {
    let mut current = 0.0;
    let mut baseline = Some(0.0);
    for frame in frames {
        if frame.baseline.is_none() {
            baseline = None;
        }
        if frame.parent.is_some() {
            continue;
        }
        current += frame.inclusive;
        if let Some(ref mut total_base) = baseline {
            *total_base += frame.baseline.unwrap_or(0.0);
        }
    }
    ProfileTotals { current, baseline }
}

fn sort_function_costs(grouped: &mut [FunctionCost], compare: bool) {
    // Rust's `slice::sort_by` is a stable sort, matching JS `toSorted`.
    grouped.sort_by(|a, b| {
        let va = if compare {
            (a.inclusive - a.baseline).abs()
        } else {
            a.self_weight
        };
        let vb = if compare {
            (b.inclusive - b.baseline).abs()
        } else {
            b.self_weight
        };
        vb.total_cmp(&va)
    });
}

fn compute_functions(
    frames: &[ProfileFrame],
    exact: Option<&[ProfileFunction]>,
    compare: bool,
) -> Vec<FunctionCost> {
    if let Some(exact) = exact {
        let mut costs: Vec<FunctionCost> = exact
            .iter()
            .map(|f| FunctionCost {
                index: f.index,
                name: f.name.clone(),
                self_weight: f.self_weight,
                inclusive: f.inclusive,
                baseline: f.baseline.unwrap_or(0.0),
            })
            .collect();
        sort_function_costs(&mut costs, compare);
        return costs;
    }

    let score = |idx: usize| -> f64 {
        frames.get(idx).map_or(0.0, |f| {
            if compare {
                (f.inclusive - f.baseline.unwrap_or(0.0)).abs()
            } else {
                f.self_weight
            }
        })
    };

    // Preserve first-seen insertion order via an index vec + BTreeMap lookup so
    // ties break identically to JS `Map.prototype.values()` + `Array.prototype.toSorted`.
    let mut grouped: Vec<FunctionCost> = Vec::new();
    let mut lookup: BTreeMap<String, usize> = BTreeMap::new();
    let mut active: BTreeSet<String> = BTreeSet::new();
    let mut path: Vec<Option<String>> = Vec::new();

    for (index, frame) in frames.iter().enumerate() {
        while path.len() > frame.depth {
            if let Some(Some(key)) = path.pop() {
                active.remove(&key);
            }
        }
        let parent_key = frame
            .parent
            .and_then(|p| frames.get(p))
            .map(|p| p.key.as_str());
        let key = match parent_key {
            Some(pk)
                if !pk.is_empty()
                    && frame.key.starts_with(pk)
                    && frame.key.as_bytes().get(pk.len()) == Some(&b'[') =>
            {
                frame.key[pk.len()..].to_owned()
            }
            _ => frame.key.clone(),
        };

        let slot = if let Some(&slot) = lookup.get(&key) {
            slot
        } else {
            let slot = grouped.len();
            grouped.push(FunctionCost {
                index: isize::try_from(index).unwrap_or(-1),
                name: frame.name.clone(),
                self_weight: 0.0,
                inclusive: 0.0,
                baseline: 0.0,
            });
            lookup.insert(key.clone(), slot);
            slot
        };

        let is_active = active.contains(&key);
        let cost = &mut grouped[slot];
        cost.self_weight += frame.self_weight;
        let current_idx = usize::try_from(cost.index).unwrap_or(usize::MAX);
        if (!compare || !is_active) && score(index) > score(current_idx) {
            cost.index = isize::try_from(index).unwrap_or(-1);
        }
        if is_active {
            path.push(None);
        } else {
            cost.inclusive += frame.inclusive;
            cost.baseline += frame.baseline.unwrap_or(0.0);
            active.insert(key.clone());
            path.push(Some(key));
        }
    }

    sort_function_costs(&mut grouped, compare);
    grouped
}

fn compute_layout(frames: &[ProfileFrame], diff: bool) -> Result<TreeLayout, Error> {
    let n = frames.len();
    let mut weight = vec![0.0_f64; n];
    let mut start = vec![0.0_f64; n];
    let mut levels: Vec<Vec<usize>> = Vec::new();
    let mut total = 0.0_f64;

    for i in (0..n).rev() {
        let frame = &frames[i];
        if let Some(parent) = frame.parent {
            let valid_parent = parent < i
                && frames
                    .get(parent)
                    .is_some_and(|pf| frame.depth > 0 && pf.depth == frame.depth - 1);
            if !valid_parent {
                return Err(Error::Invalid("Invalid profile parent".to_owned()));
            }
        }
        let base_w = if diff {
            frame.baseline.unwrap_or(0.0)
        } else {
            0.0
        };
        let size = frame.inclusive.max(base_w).max(weight[i]);
        weight[i] = size;
        if let Some(parent) = frame.parent {
            weight[parent] += size;
        } else {
            total += size;
        }
    }

    let mut cursors = vec![0.0_f64; n + 1];
    for (i, frame) in frames.iter().enumerate() {
        let slot = frame.parent.unwrap_or(n);
        let x = cursors[slot];
        start[i] = x;
        cursors[i] = x;
        cursors[slot] = x + weight[i];
        if levels.len() <= frame.depth {
            levels.resize_with(frame.depth + 1, Vec::new);
        }
        levels[frame.depth].push(i);
    }

    Ok(TreeLayout {
        levels,
        start,
        weight,
        total,
    })
}

/// Computes the visible rows and columnar `HostValue::Table` for a profile mark.
#[expect(
    clippy::too_many_lines,
    reason = "handles functions, tree, and flame/differential columnar projections cleanly"
)]
pub fn tree_slice(
    mark: ProfileMark,
    tree: &ProfileTree,
    width: f64,
    offset: f64,
    height: f64,
    focus: Option<&str>,
) -> Result<TreeSlice, Error> {
    let frames = &tree.frames;
    let profile = compute_totals(frames);
    let compare = mark == ProfileMark::Comparison;
    if (compare || mark == ProfileMark::Differential) && profile.baseline.is_none() {
        return Err(Error::Invalid(format!(
            "{}: requires a baseline profile",
            mark.as_str()
        )));
    }

    let step = LEVEL_HEIGHT;
    let first_f = (offset / step).floor().max(0.0);
    let last_f = ((offset + height) / step).ceil().max(0.0);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped non-negative scroll row indices"
    )]
    let (first, last) = (first_f as usize, last_f as usize);
    let top = first_f * step - offset;

    if mark == ProfileMark::Functions || compare {
        let costs = compute_functions(frames, tree.functions.as_deref(), compare);
        let end = last.min(costs.len());
        let start_idx = first.min(end);
        let visible = &costs[start_idx..end];
        let peak_delta = if compare {
            costs
                .first()
                .map_or(0.0, |p| (p.inclusive - p.baseline).abs())
        } else {
            0.0
        };
        let n = visible.len();
        let mut indices = Vec::with_capacity(n);
        let mut names = Vec::with_capacity(n);
        let mut selfs = Vec::with_capacity(n);
        let mut inclusives = Vec::with_capacity(n);
        let mut baselines = if compare {
            Vec::with_capacity(n)
        } else {
            Vec::new()
        };
        for c in visible {
            indices.push(c.index);
            names.push(c.name.clone());
            selfs.push(c.self_weight);
            inclusives.push(c.inclusive);
            if compare {
                baselines.push(c.baseline);
            }
        }
        let mut columns = vec![
            Column {
                name: "name".to_owned(),
                data: ColumnData::Str {
                    values: names,
                    valid: None,
                },
            },
            Column {
                name: "self".to_owned(),
                data: ColumnData::F64 {
                    values: selfs,
                    valid: None,
                },
            },
            Column {
                name: "inclusive".to_owned(),
                data: ColumnData::F64 {
                    values: inclusives,
                    valid: None,
                },
            },
        ];
        if compare {
            columns.push(Column {
                name: "baseline".to_owned(),
                data: ColumnData::F64 {
                    values: baselines,
                    valid: None,
                },
            });
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "profile function counts fit comfortably in f64 mantissa"
        )]
        let total = (costs.len() as f64) * step;
        return Ok(TreeSlice {
            indices,
            rows: Table {
                row_count: n,
                columns,
            },
            peak_delta: Some(peak_delta),
            profile,
            unit: tree.unit.clone(),
            top,
            step,
            total,
        });
    }

    if mark == ProfileMark::Tree {
        let end = last.min(frames.len());
        let start_idx = first.min(end);
        let n = end.saturating_sub(start_idx);
        let mut indices = Vec::with_capacity(n);
        let mut names = Vec::with_capacity(n);
        let mut depths = Vec::with_capacity(n);
        let mut selfs = Vec::with_capacity(n);
        let mut inclusives = Vec::with_capacity(n);
        let mut baselines = Vec::with_capacity(n);
        let mut base_valid = Vec::with_capacity(n);
        let mut any_base = false;
        let mut any_null_base = false;

        for (i, f) in frames[start_idx..end].iter().enumerate() {
            indices.push(isize::try_from(start_idx + i).unwrap_or(-1));
            names.push(f.name.clone());
            #[expect(clippy::cast_precision_loss, reason = "stack depth fits in f64")]
            depths.push(f.depth as f64);
            selfs.push(f.self_weight);
            inclusives.push(f.inclusive);
            if let Some(b) = f.baseline {
                baselines.push(b);
                base_valid.push(true);
                any_base = true;
            } else {
                baselines.push(0.0);
                base_valid.push(false);
                any_null_base = true;
            }
        }
        let mut columns = vec![
            Column {
                name: "name".to_owned(),
                data: ColumnData::Str {
                    values: names,
                    valid: None,
                },
            },
            Column {
                name: "depth".to_owned(),
                data: ColumnData::F64 {
                    values: depths,
                    valid: None,
                },
            },
            Column {
                name: "self".to_owned(),
                data: ColumnData::F64 {
                    values: selfs,
                    valid: None,
                },
            },
            Column {
                name: "inclusive".to_owned(),
                data: ColumnData::F64 {
                    values: inclusives,
                    valid: None,
                },
            },
        ];
        if any_base {
            columns.push(Column {
                name: "baseline".to_owned(),
                data: ColumnData::F64 {
                    values: baselines,
                    valid: any_null_base.then_some(base_valid),
                },
            });
        }
        #[expect(clippy::cast_precision_loss, reason = "frame count fits in f64")]
        let total = (frames.len() as f64) * step;
        return Ok(TreeSlice {
            indices,
            rows: Table {
                row_count: n,
                columns,
            },
            peak_delta: None,
            profile,
            unit: tree.unit.clone(),
            top,
            step,
            total,
        });
    }

    let layout = compute_layout(frames, mark == ProfileMark::Differential)?;
    let root = match focus {
        None => None,
        Some(key) => {
            let found = frames
                .iter()
                .position(|f| f.key == key)
                .ok_or_else(|| Error::Invalid("Focused stack is no longer present".to_owned()))?;
            Some(found)
        }
    };
    let base = root.map_or(0, |r| frames[r].depth);
    let left = root.map_or(0.0, |r| layout.start[r]);
    let root_weight = root.map_or(layout.total, |r| layout.weight[r]);
    let denom = if root_weight == 0.0 { 1.0 } else { root_weight };
    let scale = width / denom;

    let mut indices = Vec::new();
    let mut names = Vec::new();
    let mut depths = Vec::new();
    let mut selfs = Vec::new();
    let mut inclusives = Vec::new();
    let mut baselines = Vec::new();
    let mut base_valid = Vec::new();
    let mut any_base = false;
    let mut any_null_base = false;
    let mut xs = Vec::new();
    let mut ends = Vec::new();
    let mut ys = Vec::new();

    let start_depth = first.saturating_add(base);
    let end_depth = last.saturating_add(base).min(layout.levels.len());
    for depth in start_depth..end_depth {
        #[expect(clippy::cast_precision_loss, reason = "stack depth fits in f64")]
        let y = ((depth - base) as f64).mul_add(step, -offset);
        for &i in &layout.levels[depth] {
            let from = layout.start[i] - left;
            let x = js_round(from * scale).max(0.0);
            if x >= width {
                break;
            }
            let end = js_round((from + layout.weight[i]) * scale).min(width);
            if end <= x {
                continue;
            }
            if indices.len() >= MAX_FRAMES {
                return Err(Error::Invalid(
                    "Too many visible frames; zoom in".to_owned(),
                ));
            }
            let f = &frames[i];
            indices.push(isize::try_from(i).unwrap_or(-1));
            names.push(f.name.clone());
            #[expect(clippy::cast_precision_loss, reason = "stack depth fits in f64")]
            depths.push(f.depth as f64);
            selfs.push(f.self_weight);
            inclusives.push(f.inclusive);
            if let Some(b) = f.baseline {
                baselines.push(b);
                base_valid.push(true);
                any_base = true;
            } else {
                baselines.push(0.0);
                base_valid.push(false);
                any_null_base = true;
            }
            xs.push(x);
            ends.push(end);
            ys.push(y);
        }
    }

    let n = indices.len();
    let mut columns = vec![
        Column {
            name: "name".to_owned(),
            data: ColumnData::Str {
                values: names,
                valid: None,
            },
        },
        Column {
            name: "depth".to_owned(),
            data: ColumnData::F64 {
                values: depths,
                valid: None,
            },
        },
        Column {
            name: "self".to_owned(),
            data: ColumnData::F64 {
                values: selfs,
                valid: None,
            },
        },
        Column {
            name: "inclusive".to_owned(),
            data: ColumnData::F64 {
                values: inclusives,
                valid: None,
            },
        },
        Column {
            name: "x".to_owned(),
            data: ColumnData::F64 {
                values: xs,
                valid: None,
            },
        },
        Column {
            name: "end".to_owned(),
            data: ColumnData::F64 {
                values: ends,
                valid: None,
            },
        },
        Column {
            name: "y".to_owned(),
            data: ColumnData::F64 {
                values: ys,
                valid: None,
            },
        },
    ];
    if any_base {
        columns.push(Column {
            name: "baseline".to_owned(),
            data: ColumnData::F64 {
                values: baselines,
                valid: any_null_base.then_some(base_valid),
            },
        });
    }

    #[expect(clippy::cast_precision_loss, reason = "level count fits in f64")]
    let total = (layout.levels.len().saturating_sub(base) as f64) * step;
    Ok(TreeSlice {
        indices,
        rows: Table {
            row_count: n,
            columns,
        },
        peak_delta: None,
        profile,
        unit: tree.unit.clone(),
        top,
        step,
        total,
    })
}

/// Converts a full [`ProfileTree`] to a columnar [`Table`] for custom `.wasm` plugins.
#[must_use]
pub fn tree_to_columnar(tree: &ProfileTree) -> Table {
    let n = tree.frames.len();
    let mut keys = Vec::with_capacity(n);
    let mut names = Vec::with_capacity(n);
    let mut parents = Vec::with_capacity(n);
    let mut parent_valid = Vec::with_capacity(n);
    let mut any_null_parent = false;
    let mut depths = Vec::with_capacity(n);
    let mut selfs = Vec::with_capacity(n);
    let mut inclusives = Vec::with_capacity(n);
    let mut baselines = Vec::with_capacity(n);
    let mut base_valid = Vec::with_capacity(n);
    let mut any_base = false;
    let mut any_null_base = false;

    for f in &tree.frames {
        keys.push(f.key.clone());
        names.push(f.name.clone());
        if let Some(p) = f.parent {
            #[expect(clippy::cast_precision_loss, reason = "frame index fits in f64")]
            parents.push(p as f64);
            parent_valid.push(true);
        } else {
            parents.push(0.0);
            parent_valid.push(false);
            any_null_parent = true;
        }
        #[expect(clippy::cast_precision_loss, reason = "depth fits in f64")]
        depths.push(f.depth as f64);
        selfs.push(f.self_weight);
        inclusives.push(f.inclusive);
        if let Some(b) = f.baseline {
            baselines.push(b);
            base_valid.push(true);
            any_base = true;
        } else {
            baselines.push(0.0);
            base_valid.push(false);
            any_null_base = true;
        }
    }

    let mut columns = vec![
        Column {
            name: "key".to_owned(),
            data: ColumnData::Str {
                values: keys,
                valid: None,
            },
        },
        Column {
            name: "name".to_owned(),
            data: ColumnData::Str {
                values: names,
                valid: None,
            },
        },
        Column {
            name: "parent".to_owned(),
            data: ColumnData::F64 {
                values: parents,
                valid: any_null_parent.then_some(parent_valid),
            },
        },
        Column {
            name: "depth".to_owned(),
            data: ColumnData::F64 {
                values: depths,
                valid: None,
            },
        },
        Column {
            name: "self".to_owned(),
            data: ColumnData::F64 {
                values: selfs,
                valid: None,
            },
        },
        Column {
            name: "inclusive".to_owned(),
            data: ColumnData::F64 {
                values: inclusives,
                valid: None,
            },
        },
    ];
    if any_base {
        columns.push(Column {
            name: "baseline".to_owned(),
            data: ColumnData::F64 {
                values: baselines,
                valid: any_null_base.then_some(base_valid),
            },
        });
    }
    Table {
        row_count: n,
        columns,
    }
}
