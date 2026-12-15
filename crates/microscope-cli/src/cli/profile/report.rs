use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Write;

use super::symbol_norm::{
    PairedMatch, grouped_display_name, pair_normalized_diffs, paired_display_name,
};
use anyhow::{Context as _, Result, bail, ensure};
use microscope_engine::profiler::{
    CallTree, CodeBlock, Cost, Costs, DiffTree, Disassembly, Granularity, InstructionCost, Keys,
    Look, NO_KEY, Profile, Query, Side, Source, Transform, diff_costs, diff_trees,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    Time,
    Cycles,
    Instructions,
}

#[derive(Debug, Clone)]
pub struct MetricScale<'a> {
    pub unit: Cow<'a, str>,
    pub numerator: u128,
    pub denominator: u128,
}

impl<'a> MetricScale<'a> {
    #[expect(
        clippy::too_many_lines,
        reason = "resolves time, cycles, and instructions metrics across native and PMU-scaled profiles"
    )]
    pub fn resolve_for_event(
        profile: &'a Profile,
        source: Source,
        requested: Option<Metric>,
        event: Option<u32>,
    ) -> Result<Self> {
        let native: Cow<'a, str> = if source == Source::Samples
            && let Some(ev) = event
            && let Some(info) = profile
                .recorded_events()
                .into_iter()
                .find(|info| info.index == ev)
        {
            Cow::Owned(info.unit)
        } else {
            Cow::Borrowed(unit(profile, source))
        };
        let Some(metric) = requested else {
            return Ok(Self {
                unit: native,
                numerator: 1,
                denominator: 1,
            });
        };
        if source == Source::Waits {
            ensure!(
                metric == Metric::Time,
                "--metric {} cannot be used with --waits",
                match metric {
                    Metric::Time => "time",
                    Metric::Cycles => "cycles",
                    Metric::Instructions => "instructions",
                }
            );
            return Ok(Self {
                unit: Cow::Borrowed("nanoseconds"),
                numerator: 1,
                denominator: 1,
            });
        }
        let denominator =
            event.map_or_else(|| profile.total_weight(), |ev| profile.event_totals(ev).1);
        match metric {
            Metric::Time => {
                if native == "nanoseconds" {
                    Ok(Self {
                        unit: Cow::Borrowed("nanoseconds"),
                        numerator: 1,
                        denominator: 1,
                    })
                } else {
                    bail!(
                        "--metric time requires a time-weighted profile (this profile was recorded in {native})"
                    );
                }
            }
            Metric::Cycles => {
                if native == "cycles" {
                    return Ok(Self {
                        unit: Cow::Borrowed("cycles"),
                        numerator: 1,
                        denominator: 1,
                    });
                }
                ensure!(
                    native == "nanoseconds",
                    "--metric cycles requires a cycles or cpu-clock profile (this profile was recorded in {native})"
                );
                let pmu = profile
                    .setting("pmu cycles")
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|&c| c > 0)
                    .context(
                        "--metric cycles requires hardware cycle counters (no recorded PMU cycles in profile)",
                    )?;
                Ok(Self {
                    unit: Cow::Borrowed("cycles"),
                    numerator: u128::from(pmu),
                    denominator: u128::from(denominator),
                })
            }
            Metric::Instructions => {
                if native == "instructions" {
                    return Ok(Self {
                        unit: Cow::Borrowed("instructions"),
                        numerator: 1,
                        denominator: 1,
                    });
                }
                ensure!(
                    native == "nanoseconds",
                    "--metric instructions requires an instructions or cpu-clock profile (this profile was recorded in {native})"
                );
                let pmu = profile
                    .setting("pmu instructions")
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|&c| c > 0)
                    .context(
                        "--metric instructions requires hardware instruction counters (no recorded PMU instructions in profile)",
                    )?;
                Ok(Self {
                    unit: Cow::Borrowed("instructions"),
                    numerator: u128::from(pmu),
                    denominator: u128::from(denominator),
                })
            }
        }
    }

    #[must_use]
    pub const fn is_identity(&self) -> bool {
        self.numerator == self.denominator
    }

    #[must_use]
    pub fn scale(&self, value: u64) -> u64 {
        if self.is_identity() {
            return value;
        }
        if value == 0 || self.denominator == 0 {
            return 0;
        }
        let scaled = (u128::from(value)
            .saturating_mul(self.numerator)
            .saturating_add(self.denominator / 2))
            / self.denominator;
        u64::try_from(scaled).unwrap_or(u64::MAX)
    }

    pub fn scale_costs(&self, costs: &mut Costs) {
        if self.is_identity() {
            return;
        }
        costs.weight = self.scale(costs.weight);
        for row in &mut costs.rows {
            row.own = self.scale(row.own);
            row.total = self.scale(row.total);
        }
    }

    pub fn scale_tree(&self, tree: &mut CallTree) {
        if self.is_identity() {
            return;
        }
        tree.weight = self.scale(tree.weight);
        for own in &mut tree.own {
            *own = self.scale(*own);
        }
        for total in &mut tree.total {
            *total = self.scale(*total);
        }
    }

    #[allow(
        dead_code,
        reason = "used by cli/profile.rs; tests/report.rs includes this file directly via #[path]"
    )]
    pub fn scale_disassembly(&self, disasm: &mut Disassembly) {
        if self.is_identity() {
            return;
        }
        disasm.weight = self.scale(disasm.weight);
        for block in &mut disasm.blocks {
            for instruction in &mut block.instructions {
                instruction.own = self.scale(instruction.own);
                instruction.total = self.scale(instruction.total);
            }
        }
    }

    fn scale_butterfly(&self, butterfly: &mut Butterfly) {
        if self.is_identity() {
            return;
        }
        butterfly.profile_total = self.scale(butterfly.profile_total);
        butterfly.total = self.scale(butterfly.total);
        butterfly.own = self.scale(butterfly.own);
        self.scale_costs(&mut butterfly.lines);
        self.scale_costs(&mut butterfly.callers);
        self.scale_costs(&mut butterfly.callees);
    }
}

#[allow(
    dead_code,
    reason = "used by cli/profile.rs; tests/report.rs includes this file directly via #[path]"
)]
#[expect(
    clippy::cast_precision_loss,
    reason = "GHz display needs no more precision than f64's"
)]
pub fn effective_clock_ghz(profile: &Profile) -> Option<f64> {
    if profile.setting("weight").unwrap_or("nanoseconds") != "nanoseconds" {
        return None;
    }
    let cycles = profile
        .setting("pmu cycles")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&c| c > 0)?;
    let total_ns = profile.total_weight();
    (total_ns > 0).then(|| cycles as f64 / total_ns as f64)
}

#[allow(
    dead_code,
    reason = "used by cli/profile.rs; tests/report.rs includes this file directly via #[path]"
)]
pub fn format_weight(value: i128, unit: &str, signed: bool) -> String {
    weight(value, unit, signed)
}

pub struct Options<'a> {
    pub tree: bool,
    pub limit: usize,
    pub min_percent: f64,
    pub max_depth: Option<usize>,
    pub granularity: Granularity,
    pub source: Source,
    pub look: Look,
    pub focus: Option<&'a str>,

    pub invert: bool,

    pub reshapes: &'a [Reshape],

    pub threads: Option<&'a [u32]>,
    pub base_threads: Option<&'a [u32]>,
    pub metric: Option<Metric>,
    pub event: Option<u32>,
    pub base_event: Option<u32>,
    pub normalize_symbols: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reshape {
    Merge(String),

    Drop(String),

    Collapse(String),

    Cycles,
}

pub fn transforms(
    keys: &Keys<'_>,
    costs: Option<&std::cell::OnceCell<Costs>>,
    compute_costs: impl Fn() -> Costs,
    reshapes: &[Reshape],
    base: bool,
    limit: usize,
) -> Result<Vec<Transform>> {
    let mut transforms = Vec::new();
    for reshape in reshapes {
        match reshape {
            Reshape::Merge(name) => {
                for key in resolve(keys, costs, &compute_costs, name, base, limit)? {
                    transforms.push(Transform::Merge(key));
                }
            }
            Reshape::Drop(name) => {
                for key in resolve(keys, costs, &compute_costs, name, base, limit)? {
                    transforms.push(Transform::Drop(key));
                }
            }
            Reshape::Collapse(name) => {
                let resolved = resolve(keys, costs, &compute_costs, name, base, limit)?;
                if !resolved.is_empty() {
                    transforms.push(Transform::CollapseRecursion(resolved));
                }
            }
            Reshape::Cycles => {
                transforms.push(Transform::CollapseCycles);
            }
        }
    }

    Ok(transforms)
}

#[expect(
    clippy::too_many_lines,
    reason = "resolves metrics, transforms, and renders flat or tree comparison"
)]
pub fn write(
    current: &Profile,
    base: Option<&Profile>,
    options: &Options<'_>,
    out: &mut impl Write,
) -> Result<()> {
    ensure!(
        options.min_percent.is_finite() && (0.0..=100.0).contains(&options.min_percent),
        "--min-percent must be between 0 and 100"
    );
    let scale =
        MetricScale::resolve_for_event(current, options.source, options.metric, options.event)?;
    let base_scale = base
        .map(|base| {
            MetricScale::resolve_for_event(base, options.source, options.metric, options.base_event)
                .context("resolving --metric for --base profile")
        })
        .transpose()?;
    if let Some(base_scale) = &base_scale {
        ensure!(
            scale.unit == base_scale.unit,
            "cannot compare profiles with different units: after is {}, before is {}",
            scale.unit,
            base_scale.unit
        );
    }
    let unit = scale.unit.as_ref();
    if let Some(name) = options.focus {
        return focus(
            current,
            base,
            options,
            &scale,
            base_scale.as_ref(),
            name,
            out,
        );
    }
    let _span = microscope_engine::span!("report diff");
    let base = base.context("a comparison needs --base FILE")?;
    let base_scale = base_scale.context("a comparison needs --base FILE")?;
    let keys = current.keys(options.granularity);
    let base_keys = base.keys(options.granularity);
    let base_selection = Query {
        source: options.source,
        look: options.look,
        threads: options.threads.map(<[u32]>::to_vec),
        event: options.event,
        ..Query::default()
    };
    let current_costs = std::cell::OnceCell::new();
    let query = Query {
        transforms: transforms(
            &keys,
            Some(&current_costs),
            || keys.functions(&base_selection),
            options.reshapes,
            false,
            options.limit,
        )?,
        ..base_selection
    };
    let base_selection_other = Query {
        source: options.source,
        look: options.look,
        threads: options.base_threads.map(<[u32]>::to_vec),
        event: options.base_event,
        ..Query::default()
    };
    let base_costs = std::cell::OnceCell::new();
    let base_query = Query {
        transforms: transforms(
            &base_keys,
            Some(&base_costs),
            || base_keys.functions(&base_selection_other),
            options.reshapes,
            true,
            options.limit,
        )
        .context("resolving --base profile")?,
        ..base_selection_other
    };
    let mut costs = keys.functions(&query);
    let mut base_costs = base_keys.functions(&base_query);
    scale.scale_costs(&mut costs);
    base_scale.scale_costs(&mut base_costs);
    if !scale.is_identity() || !base_scale.is_identity() {
        writeln!(
            out,
            "Metric: {unit} (per-function shares scaled by recorded PMU total)"
        )?;
    }
    total(base_costs.weight, costs.weight, unit, out)?;
    writeln!(out)?;

    if options.tree {
        let mut tree = keys.aggregate(&query);
        let mut base_tree = base_keys.aggregate(&base_query);
        scale.scale_tree(&mut tree);
        base_scale.scale_tree(&mut base_tree);
        compared_tree((&keys, &tree), (&base_keys, &base_tree), options, unit, out)?;
    } else {
        let mut rows = pair_normalized_diffs(
            diff_costs((&keys, &costs), (&base_keys, &base_costs)),
            &keys,
            &base_keys,
            options.normalize_symbols,
        );
        rows.retain(|row| row.cost.own > 0 || row.cost.base_own > 0);
        rows.sort_by_key(|row| std::cmp::Reverse(row.cost.own.abs_diff(row.cost.base_own)));
        writeln!(out, "Own cost (after - before):")?;
        let rows = rows.iter().take(options.limit).map(|row| {
            let label = display_diff_row(&keys, &base_keys, row);
            (
                comparison(row.cost.base_own, row.cost.own, unit).to_vec(),
                label,
            )
        });
        table(&COMPARISON, "function", rows, out)?;
    }
    Ok(())
}

fn total(before: u64, after: u64, unit: &str, out: &mut impl Write) -> Result<()> {
    writeln!(
        out,
        "Total: {} → {} ({})",
        weight(before.into(), unit, false),
        weight(after.into(), unit, false),
        relative(before, after)
    )?;
    Ok(())
}

#[expect(
    clippy::indexing_slicing,
    reason = "a tree has one entry per node in each column, and its links name its own nodes"
)]
fn compared_tree(
    (keys, tree): (&Keys<'_>, &CallTree),
    (base_keys, base_tree): (&Keys<'_>, &CallTree),
    options: &Options<'_>,
    unit: &str,
    out: &mut impl Write,
) -> Result<()> {
    let diff = diff_trees((keys, tree), (base_keys, base_tree));
    let rows = tree_order(&diff).into_iter().filter_map(|node| {
        if options
            .max_depth
            .is_some_and(|max| diff.depth[node] as usize > max)
        {
            return None;
        }
        let shown = percent(diff.total[node], tree.weight)
            .max(percent(diff.base_total[node], base_tree.weight))
            >= options.min_percent;
        shown.then(|| {
            let [before, after, change, relative] =
                comparison(diff.base_total[node], diff.total[node], unit);
            let [own_before, own_after, own_change, _] =
                comparison(diff.base_own[node], diff.own[node], unit);
            (
                vec![
                    before, after, change, relative, own_before, own_after, own_change,
                ],
                format!(
                    "{}{}",
                    "  ".repeat(diff.depth[node] as usize),
                    on_side(keys, base_keys, diff.side[node]).exact_name(diff.key[node])
                ),
            )
        })
    });
    writeln!(
        out,
        "Total cost through each path, then own cost (after - before):"
    )?;
    table(
        &[
            "before",
            "after",
            "change",
            "",
            "own before",
            "own after",
            "own change",
        ],
        "function",
        rows,
        out,
    )
}

fn resolve(
    keys: &Keys<'_>,
    costs_cell: Option<&std::cell::OnceCell<Costs>>,
    compute_costs: &impl Fn() -> Costs,
    name: &str,
    base: bool,
    limit: usize,
) -> Result<Vec<u32>> {
    let named = keys.named(name);
    if named.is_empty() && base {
        return Ok(Vec::new());
    }
    if named.is_empty() {
        let similar = keys.similar(name, 10);
        if similar.is_empty() {
            anyhow::bail!("nothing in the profile is named {name}");
        }
        let candidates = similar
            .iter()
            .map(|&key| format!("  {}", keys.exact_name(key)))
            .collect::<Vec<_>>()
            .join("\n");
        anyhow::bail!(
            "nothing in the profile is named {name}; names that contain it:\n{candidates}"
        );
    }
    if named.len() == 1 || keys.same_function(&named) {
        return Ok(named);
    }
    let costs = costs_cell.map(|cell| cell.get_or_init(compute_costs));
    keys.resolve_named(name, costs, false, limit)
        .map_err(|message| anyhow::anyhow!("{message}"))
}

struct Butterfly {
    profile_total: u64,
    total: u64,
    own: u64,
    lines: Costs,
    callers: Costs,
    callees: Costs,
}

#[expect(
    clippy::indexing_slicing,
    reason = "a tree has one entry per node in each column, and its links name its own nodes"
)]
fn butterfly(keys: &Keys<'_>, query: &Query, focused: &[u32]) -> Butterfly {
    let costs = keys.functions(query);
    let profile_total = costs.weight;
    let mut own = 0u64;
    let mut lines = BTreeMap::<u32, u64>::new();
    for cost in &costs.rows {
        if focused.contains(&cost.key) {
            own += cost.own;
            if cost.own > 0 {
                *lines.entry(cost.key).or_default() += cost.own;
            }
        }
    }
    let tree = keys.aggregate(query);
    let mut total = 0u64;
    let mut incoming = BTreeMap::<u32, u64>::new();
    let mut outgoing = BTreeMap::<u32, u64>::new();
    let mut node = 0;
    while node < tree.len() {
        if !focused.contains(&tree.key[node]) {
            node += 1;
            continue;
        }
        total += tree.total[node];
        let parent = tree.parent[node];
        if parent != NO_KEY {
            *incoming.entry(tree.key[parent as usize]).or_default() += tree.total[node];
        }
        let mut child = node + 1;
        while child < tree.end[node] as usize {
            *outgoing.entry(tree.key[child]).or_default() += tree.total[child];
            child = tree.end[child] as usize;
        }
        node = tree.end[node] as usize;
    }
    let costs = |entries: BTreeMap<u32, u64>| Costs {
        weight: total,
        rows: entries
            .into_iter()
            .map(|(key, weight)| Cost {
                key,
                own: weight,
                total: weight,
            })
            .collect(),
    };
    Butterfly {
        profile_total,
        total,
        own,
        lines: costs(lines),
        callers: costs(incoming),
        callees: costs(outgoing),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "handles focus resolution, optional --base comparison, and tree/butterfly dispatch"
)]
fn focus(
    current: &Profile,
    base: Option<&Profile>,
    options: &Options<'_>,
    scale: &MetricScale<'_>,
    base_scale: Option<&MetricScale<'_>>,
    name: &str,
    out: &mut impl Write,
) -> Result<()> {
    let _span = microscope_engine::span!("report focus");
    let keys = current.keys(options.granularity);
    ensure!(
        options.granularity != Granularity::PhysicalFunction
            || !keys.named(name).is_empty()
            || current.keys(Granularity::Function).named(name).is_empty(),
        "{name} is only ever inlined, so --fold-inlines folds it into its callers; \
         focus on it without --fold-inlines"
    );
    let base_selection = Query {
        source: options.source,
        look: options.look,
        threads: options.threads.map(<[u32]>::to_vec),
        event: options.event,
        ..Query::default()
    };
    let sample_costs = std::cell::OnceCell::new();
    let compute_current = || keys.functions(&base_selection);
    let focused_keys = resolve(
        &keys,
        Some(&sample_costs),
        &compute_current,
        name,
        false,
        options.limit,
    )?;
    // When a short/suffix query resolved to a specific qualified function name on
    // the current side, match the same resolved function name in --base so the two
    // sides never silently compare different functions.
    let base_focus_name = (options.granularity != Granularity::Line)
        .then(|| {
            focused_keys
                .first()
                .map(|&key| keys.name(key))
                .filter(|resolved| resolved != name && keys.same_function(&focused_keys))
        })
        .flatten();
    let base_target = base_focus_name.as_deref().unwrap_or(name);
    let base_keys = base.map(|base| base.keys(options.granularity));
    let base_selection_other = Query {
        source: options.source,
        look: options.look,
        threads: options.base_threads.map(<[u32]>::to_vec),
        event: options.base_event,
        ..Query::default()
    };
    let base_sample_costs = std::cell::OnceCell::new();
    let base_focused = base_keys
        .as_ref()
        .map(|keys| {
            let compute_base = || keys.functions(&base_selection_other);
            resolve(
                keys,
                Some(&base_sample_costs),
                &compute_base,
                base_target,
                true,
                options.limit,
            )
        })
        .transpose()
        .context("resolving focus in --base profile")?;
    let query = Query {
        transforms: transforms(
            &keys,
            Some(&sample_costs),
            compute_current,
            options.reshapes,
            false,
            options.limit,
        )?,
        ..base_selection
    };
    let base_query = base_keys
        .as_ref()
        .map(|keys| -> Result<Query> {
            let compute_base = || keys.functions(&base_selection_other);
            Ok(Query {
                transforms: transforms(
                    keys,
                    Some(&base_sample_costs),
                    compute_base,
                    options.reshapes,
                    true,
                    options.limit,
                )
                .context("resolving --base profile")?,
                ..base_selection_other.clone()
            })
        })
        .transpose()?;
    let unit = scale.unit.as_ref();
    let mut focused = butterfly(&keys, &query, &focused_keys);
    scale.scale_butterfly(&mut focused);
    let before = base_keys
        .as_ref()
        .zip(base_focused.as_deref())
        .zip(base_query.as_ref())
        .map(|((keys, focused), query)| {
            let mut b = butterfly(keys, query, focused);
            if let Some(bs) = base_scale {
                bs.scale_butterfly(&mut b);
            }
            b
        });
    let profile_total = focused.profile_total;
    if let Some(before) = &before {
        total(before.profile_total, profile_total, unit, out)?;
    }
    writeln!(out, "Focus: {name}")?;
    if let Some(before) = &before {
        let rows = [
            (before.total, focused.total, "total"),
            (before.own, focused.own, "own"),
        ]
        .map(|(before, after, name)| (comparison(before, after, unit).to_vec(), name.to_owned()));
        table(&COMPARISON, "cost", rows, out)?;
    } else if profile_total > 0 {
        writeln!(
            out,
            "Total: {} ({:.1}% of total)",
            weight(focused.total.into(), unit, false),
            percent(focused.total, profile_total)
        )?;
        writeln!(
            out,
            "Own: {} ({:.1}% of total)",
            weight(focused.own.into(), unit, false),
            percent(focused.own, profile_total)
        )?;
    } else {
        writeln!(out, "Total: {}", weight(focused.total.into(), unit, false))?;
        writeln!(out, "Own: {}", weight(focused.own.into(), unit, false))?;
    }
    if options.tree {
        let mut selected = query;
        selected.transforms.push(Transform::Focus(focused_keys));
        selected.invert = options.invert;
        let mut tree = keys.aggregate(&selected);
        scale.scale_tree(&mut tree);
        if let Some(((base_keys, base_focused), mut base_query)) =
            base_keys.as_ref().zip(base_focused).zip(base_query)
        {
            base_query.transforms.push(Transform::Focus(base_focused));
            base_query.invert = options.invert;
            let mut base_tree = base_keys.aggregate(&base_query);
            if let Some(bs) = base_scale {
                bs.scale_tree(&mut base_tree);
            }
            return compared_tree((&keys, &tree), (base_keys, &base_tree), options, unit, out);
        }
        focused_tree(&keys, &tree, options, unit, out)?;
    } else {
        let multi_line =
            focused_keys.len() > 1 || base_focused.as_ref().is_some_and(|keys| keys.len() > 1);
        write_butterfly(
            (&keys, &focused),
            base_keys.as_ref().zip(before.as_ref()),
            multi_line,
            options,
            unit,
            out,
        )?;
    }
    Ok(())
}

fn write_butterfly(
    (keys, focused): (&Keys<'_>, &Butterfly),
    base: Option<(&Keys<'_>, &Butterfly)>,
    multi_line: bool,
    options: &Options<'_>,
    unit: &str,
    out: &mut impl Write,
) -> Result<()> {
    if multi_line {
        writeln!(out, "Lines (own):")?;
        relations(
            (keys, &focused.lines),
            base.map(|(keys, before)| (keys, &before.lines)),
            options,
            unit,
            out,
        )?;
    }
    writeln!(out, "Callers (outermost occurrence):")?;
    relations(
        (keys, &focused.callers),
        base.map(|(keys, before)| (keys, &before.callers)),
        options,
        unit,
        out,
    )?;
    writeln!(out, "Callees (outermost occurrence):")?;
    relations(
        (keys, &focused.callees),
        base.map(|(keys, before)| (keys, &before.callees)),
        options,
        unit,
        out,
    )
}

#[expect(
    clippy::indexing_slicing,
    reason = "CallTree invariant guarantees node < tree.end[node] <= tree.len()"
)]
fn direct_children(tree: &CallTree, range: std::ops::Range<usize>) -> Vec<usize> {
    let mut children = Vec::new();
    let mut cursor = range.start;
    while cursor < range.end {
        children.push(cursor);
        let next = tree.end[cursor] as usize;
        debug_assert!(
            next > cursor && next <= range.end,
            "CallTree end must advance within parent range"
        );
        cursor = next;
    }
    children
}

fn write_focused_summary_row(
    depth: usize,
    invert: bool,
    label: &str,
    out: &mut impl Write,
) -> Result<()> {
    if invert {
        writeln!(out, "{:>7} {:>18}  {}{label}", "", "", "  ".repeat(depth))?;
    } else {
        writeln!(
            out,
            "{:>7} {:>18} {:>18}  {}{label}",
            "",
            "",
            "",
            "  ".repeat(depth)
        )?;
    }
    Ok(())
}

#[expect(
    clippy::indexing_slicing,
    reason = "CallTree columns share length tree.len(), and direct_children stays in bounds"
)]
#[expect(
    clippy::too_many_lines,
    reason = "iterative stack traversal handles pruning, max-depth, and summary formatting"
)]
fn focused_tree(
    keys: &Keys<'_>,
    tree: &CallTree,
    options: &Options<'_>,
    unit: &str,
    out: &mut impl Write,
) -> Result<()> {
    enum Entry {
        Node(usize),
        Summary { depth: usize, label: String },
    }

    if options.invert {
        writeln!(out, "{:>7} {:>18}  function", "focus%", "total")?;
    } else {
        writeln!(
            out,
            "{:>7} {:>18} {:>18}  function",
            "focus%", "total", "own"
        )?;
    }

    let kind = |count: usize| -> &'static str {
        match (options.invert, count == 1) {
            (true, true) => "caller",
            (true, false) => "callers",
            (false, true) => "callee",
            (false, false) => "callees",
        }
    };

    let roots = direct_children(tree, 0..tree.len());
    let always_keep_single_root = roots.len() == 1;
    let mut pruned_roots = 0usize;
    let mut pruned_root_weight = 0u64;
    let mut stack: Vec<Entry> = Vec::new();

    let mut kept_roots = Vec::new();
    for root in roots {
        if !always_keep_single_root && percent(tree.total[root], tree.weight) < options.min_percent
        {
            pruned_roots += 1;
            pruned_root_weight = pruned_root_weight.saturating_add(tree.total[root]);
        } else {
            kept_roots.push(root);
        }
    }
    if pruned_roots > 0 {
        let noun = if pruned_roots == 1 { "root" } else { "roots" };
        stack.push(Entry::Summary {
            depth: 0,
            label: format!(
                "... ({pruned_roots} other {noun} < {}%, total {})",
                options.min_percent,
                weight(pruned_root_weight.into(), unit, false)
            ),
        });
    }
    for root in kept_roots.into_iter().rev() {
        stack.push(Entry::Node(root));
    }

    while let Some(entry) = stack.pop() {
        match entry {
            Entry::Summary { depth, label } => {
                write_focused_summary_row(depth, options.invert, &label, out)?;
            }
            Entry::Node(node) => {
                let total = tree.total[node];
                let own = tree.own[node];
                let depth = tree.depth[node] as usize;
                let key = tree.key[node];
                write!(
                    out,
                    "{:6.2}% {:>18}",
                    percent(total, tree.weight),
                    weight(total.into(), unit, false)
                )?;
                if !options.invert {
                    write!(out, " {:>18}", weight(own.into(), unit, false))?;
                }
                writeln!(out, "  {}{}", "  ".repeat(depth), keys.exact_name(key))?;

                let end = tree.end[node] as usize;
                if node + 1 >= end {
                    continue;
                }
                let children = direct_children(tree, (node + 1)..end);

                if let Some(max_depth) = options.max_depth
                    && depth >= max_depth
                {
                    let hidden_count = children.len();
                    let hidden_weight: u64 = children
                        .iter()
                        .fold(0u64, |acc, &c| acc.saturating_add(tree.total[c]));
                    if hidden_count > 0 {
                        stack.push(Entry::Summary {
                            depth: depth + 1,
                            label: format!(
                                "... ({hidden_count} {} hidden by --max-depth {max_depth}, total {})",
                                kind(hidden_count),
                                weight(hidden_weight.into(), unit, false)
                            ),
                        });
                    }
                    continue;
                }

                let mut kept = Vec::new();
                let mut pruned_count = 0usize;
                let mut pruned_weight = 0u64;
                for child in children {
                    if percent(tree.total[child], tree.weight) < options.min_percent {
                        pruned_count += 1;
                        pruned_weight = pruned_weight.saturating_add(tree.total[child]);
                    } else {
                        kept.push(child);
                    }
                }
                if pruned_count > 0 {
                    stack.push(Entry::Summary {
                        depth: depth + 1,
                        label: format!(
                            "... ({pruned_count} other {} < {}%, total {})",
                            kind(pruned_count),
                            options.min_percent,
                            weight(pruned_weight.into(), unit, false)
                        ),
                    });
                }
                for child in kept.into_iter().rev() {
                    stack.push(Entry::Node(child));
                }
            }
        }
    }
    Ok(())
}

fn relations(
    (keys, costs): (&Keys<'_>, &Costs),
    base: Option<(&Keys<'_>, &Costs)>,
    options: &Options<'_>,
    unit: &str,
    out: &mut impl Write,
) -> Result<()> {
    if costs.rows.is_empty() && base.is_none_or(|(_, costs)| costs.rows.is_empty()) {
        writeln!(out, "  (none)")?;
    } else if let Some((base_keys, before)) = base {
        let mut rows = pair_normalized_diffs(
            diff_costs((keys, costs), (base_keys, before)),
            keys,
            base_keys,
            options.normalize_symbols,
        );
        rows.sort_by_key(|row| std::cmp::Reverse(row.cost.own.abs_diff(row.cost.base_own)));
        let rows = rows.iter().take(options.limit).map(|row| {
            let label = display_diff_row(keys, base_keys, row);
            (
                comparison(row.cost.base_own, row.cost.own, unit).to_vec(),
                label,
            )
        });
        table(&COMPARISON, "function", rows, out)?;
    } else {
        let mut rows: Vec<_> = costs.rows.iter().collect();
        rows.sort_by_key(|cost| std::cmp::Reverse(cost.own));
        for cost in rows.iter().take(options.limit) {
            writeln!(
                out,
                "{:>18}  {}",
                weight(cost.own.into(), unit, false),
                keys.exact_name(cost.key)
            )?;
        }
    }
    Ok(())
}

fn unit(profile: &Profile, source: Source) -> &str {
    match source {
        Source::Waits => "nanoseconds",
        Source::Samples => profile.setting("weight").unwrap_or("nanoseconds"),
    }
}

/// Formats a non-negative integer with ASCII thousands separators (e.g. `155,440,051`).
#[must_use]
pub fn grouped(value: u128) -> String {
    let digits = value.to_string();
    let len = digits.len();
    if len <= 3 {
        return digits;
    }
    let mut out = String::with_capacity(len + (len - 1) / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn weight(value: i128, unit: &str, signed: bool) -> String {
    let sign = if value < 0 {
        "-"
    } else if signed && value > 0 {
        "+"
    } else {
        ""
    };
    let value = value.unsigned_abs();
    if unit == "nanoseconds" {
        let millis = (value + 500_000) / 1_000_000;
        format!("{sign}{}.{:03} s", millis / 1000, millis % 1000)
    } else {
        format!("{sign}{} {unit}", grouped(value))
    }
}

const COMPARISON: [&str; 4] = ["before", "after", "change", ""];

fn comparison(before: u64, after: u64, unit: &str) -> [String; 4] {
    [
        weight(before.into(), unit, false),
        weight(after.into(), unit, false),
        weight(i128::from(after) - i128::from(before), unit, true),
        relative(before, after),
    ]
}

#[expect(
    clippy::cast_precision_loss,
    reason = "percentages need no more precision than f64's"
)]
fn relative(before: u64, after: u64) -> String {
    match (before, after) {
        (0, 0) => "=".to_owned(),
        (0, _) => "new".to_owned(),
        (_, 0) => "gone".to_owned(),
        _ => format!(
            "{:+.1}%",
            (after as f64 - before as f64) * 100.0 / before as f64
        ),
    }
}

fn table(
    headings: &[&str],
    name: &str,
    rows: impl IntoIterator<Item = (Vec<String>, String)>,
    out: &mut impl Write,
) -> Result<()> {
    let rows: Vec<_> = rows.into_iter().collect();
    let widths: Vec<usize> = headings
        .iter()
        .enumerate()
        .map(|(column, heading)| {
            rows.iter()
                .map(|(cells, _)| cells.get(column).map_or(0, String::len))
                .fold(heading.len(), usize::max)
        })
        .collect();
    let line = |cells: &mut dyn Iterator<Item = &str>, name: &str| {
        let cells: Vec<_> = cells
            .zip(&widths)
            .map(|(cell, width)| format!("{cell:>width$}"))
            .collect();
        format!("{}  {name}", cells.join("  "))
    };
    writeln!(out, "{}", line(&mut headings.iter().copied(), name))?;
    for (cells, name) in &rows {
        writeln!(out, "{}", line(&mut cells.iter().map(String::as_str), name))?;
    }
    Ok(())
}

const fn on_side<'a, 'b>(current: &'a Keys<'b>, base: &'a Keys<'b>, side: Side) -> &'a Keys<'b> {
    match side {
        Side::Current => current,
        Side::Base => base,
    }
}

fn display_diff_row(
    keys: &Keys<'_>,
    base_keys: &Keys<'_>,
    row: &super::symbol_norm::PairedDiffCost,
) -> String {
    match &row.matched {
        PairedMatch::Exact => on_side(keys, base_keys, row.cost.side).exact_name(row.cost.key),
        PairedMatch::Renamed { base_key } => {
            let display = on_side(keys, base_keys, row.cost.side).exact_name(row.cost.key);
            paired_display_name(
                &display,
                &keys.name(row.cost.key),
                &base_keys.name(*base_key),
            )
        }
        PairedMatch::Grouped {
            normalized_name,
            before_count,
            after_count,
        } => grouped_display_name(normalized_name, *before_count, *after_count),
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "percentages are display thresholds"
)]
fn percent(value: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        value as f64 * 100.0 / total as f64
    }
}

#[expect(
    clippy::indexing_slicing,
    reason = "a tree has one entry per node in each column, and its links name its own nodes"
)]
fn tree_order(tree: &DiffTree) -> Vec<usize> {
    let mut children = vec![Vec::new(); tree.len() + 1];
    for (node, &parent) in tree.parent.iter().enumerate() {
        let parent = if parent == NO_KEY {
            tree.len()
        } else {
            parent as usize
        };
        children[parent].push(node);
    }
    for siblings in &mut children {
        siblings.sort_by_key(|&node| {
            std::cmp::Reverse(tree.total[node].abs_diff(tree.base_total[node]))
        });
    }
    let mut pending: Vec<_> = children[tree.len()].iter().rev().copied().collect();
    let mut ordered = Vec::with_capacity(tree.len());
    while let Some(node) = pending.pop() {
        ordered.push(node);
        pending.extend(children[node].iter().rev().copied());
    }
    ordered
}

#[derive(Clone, Copy)]
struct BaseDisassembly<'a> {
    costs_by_offset: &'a BTreeMap<u64, (u64, u64)>,
    unit: &'a str,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "millisecond and second displays need no more precision than f64's"
)]
fn compact_weight(value: i128, unit: &str, signed: bool) -> String {
    let sign = if value < 0 {
        "-"
    } else if signed && value > 0 {
        "+"
    } else {
        ""
    };
    let abs = value.unsigned_abs();
    if unit == "nanoseconds" {
        let ms = abs as f64 / 1_000_000.0;
        if ms >= 1000.0 {
            format!("{sign}{:.2} s", ms / 1000.0)
        } else {
            format!("{sign}{ms:.1} ms")
        }
    } else {
        format!("{sign}{}", grouped(abs))
    }
}

fn blocks_match_code(before: &CodeBlock, after: &CodeBlock) -> bool {
    if before.code_hash != [0; 16] || after.code_hash != [0; 16] {
        return before.code_hash == after.code_hash;
    }
    before.instructions.len() == after.instructions.len()
        && before
            .instructions
            .iter()
            .zip(&after.instructions)
            .all(|(a, b)| {
                let before_off = a.address.saturating_sub(before.start_address);
                let after_off = b.address.saturating_sub(after.start_address);
                before_off == after_off && a.text() == b.text()
            })
}

fn block_own(block: &CodeBlock) -> u64 {
    block
        .instructions
        .iter()
        .fold(0u64, |acc, i| acc.saturating_add(i.own))
}

fn block_total(block: &CodeBlock) -> u64 {
    let total = block
        .instructions
        .iter()
        .fold(0u64, |acc, i| acc.saturating_add(i.total));
    if total > 0 { total } else { block_own(block) }
}

/// Returns `(total, own)` for instructions in `block` belonging to `name` when
/// `inlined` is true and line info matches `name`, otherwise the full block.
fn block_target_weights(name: &str, inlined: bool, block: &CodeBlock) -> (u64, u64) {
    if inlined {
        let mut matched = false;
        let mut total = 0u64;
        let mut own = 0u64;
        for instr in &block.instructions {
            if instr.lines.iter().any(|line| line.function == name) {
                matched = true;
                total = total.saturating_add(instr.total);
                own = own.saturating_add(instr.own);
            }
        }
        if matched {
            return (if total > 0 { total } else { own }, own);
        }
    }
    (block_total(block), block_own(block))
}

const COLLAPSE_BLOCK_THRESHOLD: usize = 100;
const COLLAPSE_MIN_RUN: usize = 10;
const COLLAPSE_CONTEXT: usize = 5;

/// Computes which instruction positions to display when collapsing long
/// contiguous stretches (`> 10`) of zero-sample instructions inside large
/// blocks (`> 100` instructions), preserving `±5` instructions of context
/// around every sampled instruction.
fn visible_instruction_mask(sampled: &[bool], collapse_cold: bool) -> Vec<bool> {
    let len = sampled.len();
    if !collapse_cold || len <= COLLAPSE_BLOCK_THRESHOLD || !sampled.iter().any(|&s| s) {
        return vec![true; len];
    }
    let mut keep = vec![false; len];
    for (pos, &is_sampled) in sampled.iter().enumerate() {
        if is_sampled {
            let lo = pos.saturating_sub(COLLAPSE_CONTEXT);
            let hi = (pos + COLLAPSE_CONTEXT).min(len - 1);
            if let Some(slice) = keep.get_mut(lo..=hi) {
                slice.fill(true);
            }
        }
    }
    let mut idx = 0;
    while idx < len {
        if keep.get(idx).copied().unwrap_or(true) {
            idx += 1;
            continue;
        }
        let start = idx;
        while idx < len && !keep.get(idx).copied().unwrap_or(true) {
            idx += 1;
        }
        if idx - start <= COLLAPSE_MIN_RUN
            && let Some(slice) = keep.get_mut(start..idx)
        {
            slice.fill(true);
        }
    }
    keep
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DisassemblyOptions<'a> {
    pub base_symbol: Option<&'a str>,
    pub precision: Option<microscope_engine::profiler::SamplingPrecision>,
    pub base_precision: Option<microscope_engine::profiler::SamplingPrecision>,
    pub exact_ip_samples: Option<&'a str>,
    pub stall_weighted: bool,
    pub base_stall_weighted: bool,
    pub limit: Option<usize>,
    pub min_percent: f64,
}

fn precision_label(
    precision: Option<microscope_engine::profiler::SamplingPrecision>,
    exact_ip_samples: Option<&str>,
    stall_weighted: bool,
) -> Option<String> {
    use microscope_engine::profiler::{PreciseLevel, SamplingPrecision};
    let text = match precision {
        Some(SamplingPrecision::Exact) => return None,
        Some(SamplingPrecision::AmdIbs) if stall_weighted => exact_ip_samples.map_or_else(
            || {
                "precise (amd-ibs; stall-weighted via tag-to-complete latency; pass --event cycles for dispatch counts)"
                    .to_owned()
            },
            |exact| {
                format!(
                    "precise (amd-ibs; stall-weighted via tag-to-complete latency; exact-IP samples: {exact}; pass --event cycles for dispatch counts)"
                )
            },
        ),
        Some(SamplingPrecision::AmdIbs) => exact_ip_samples.map_or_else(
            || {
                "precise IP, dispatch-tagged (amd-ibs; instructions queued behind a stall share counts)"
                    .to_owned()
            },
            |exact| {
                format!(
                    "precise IP, dispatch-tagged (amd-ibs; exact-IP samples: {exact}; instructions queued behind a stall share counts)"
                )
            },
        ),
        Some(SamplingPrecision::PreciseIp(level @ (PreciseLevel::Two | PreciseLevel::Three))) => {
            let tag = SamplingPrecision::PreciseIp(level).as_setting();
            exact_ip_samples.map_or_else(
                || format!("precise ({tag})"),
                |exact| format!("precise ({tag}; exact-IP samples: {exact})"),
            )
        }
        Some(SamplingPrecision::PreciseIp(PreciseLevel::One)) => {
            "constant-skid (precise_ip=1)".to_owned()
        }
        Some(SamplingPrecision::SoftwareClock) => {
            "software timer (samples reflect timer interrupts, not hardware stall attribution)"
                .to_owned()
        }
        Some(SamplingPrecision::Imprecise) => {
            "imprecise (skid possible; samples may land 1\u{2013}2 instructions after the stalling load/branch)"
                .to_owned()
        }
        None => "unknown (precision not recorded)".to_owned(),
    };
    Some(text)
}

fn precision_short_name(
    precision: Option<microscope_engine::profiler::SamplingPrecision>,
) -> &'static str {
    precision.map_or(
        "unknown",
        microscope_engine::profiler::SamplingPrecision::as_setting,
    )
}

fn displayed_instruction_count(name: &str, inlined: bool, blocks: &[CodeBlock]) -> usize {
    blocks
        .iter()
        .map(|block| {
            let filter_inlined = inlined
                && block
                    .instructions
                    .iter()
                    .any(|instruction| instruction.lines.iter().any(|line| line.function == name));
            if filter_inlined {
                block
                    .instructions
                    .iter()
                    .filter(|instruction| {
                        instruction.lines.iter().any(|line| line.function == name)
                    })
                    .count()
            } else {
                block.instructions.len()
            }
        })
        .sum()
}

#[expect(
    clippy::too_many_lines,
    reason = "formats single-profile and before/after diff disassembly sections"
)]
pub fn write_disassembly(
    name: &str,
    current: &Disassembly,
    base: Option<&Disassembly>,
    unit: &str,
    options: DisassemblyOptions<'_>,
    out: &mut impl Write,
) -> Result<()> {
    ensure!(
        options.min_percent.is_finite() && (0.0..=100.0).contains(&options.min_percent),
        "--min-percent must be between 0 and 100"
    );
    let collapse_cold = options.min_percent > 0.0;
    writeln!(out, "Module: {}", current.module)?;
    if let Some(outer) = &current.inlined_into {
        writeln!(out, "Symbol: {name} (inlined into {outer})")?;
    } else {
        writeln!(out, "Symbol: {name}")?;
    }
    let base_filter_name = options.base_symbol.unwrap_or(name);
    if let Some(base_sym) = options.base_symbol.filter(|&sym| sym != name) {
        writeln!(out, "Base symbol: {base_sym}")?;
    }
    if let Some(base) = base {
        total(base.weight, current.weight, unit, out)?;
        let before_insns = displayed_instruction_count(
            base_filter_name,
            base.inlined_into.is_some(),
            &base.blocks,
        );
        let after_insns =
            displayed_instruction_count(name, current.inlined_into.is_some(), &current.blocks);
        if before_insns > 0 || after_insns > 0 {
            writeln!(
                out,
                "Instructions: {before_insns} \u{2192} {after_insns} ({})",
                relative(before_insns as u64, after_insns as u64)
            )?;
        }
    } else {
        writeln!(out, "Total: {}", weight(current.weight.into(), unit, false))?;
    }
    if unit != "executions" {
        let attribution_changed = base.is_some()
            && (options.base_precision != options.precision
                || options.base_stall_weighted != options.stall_weighted);
        if attribution_changed {
            let short = |prec, weighted| {
                let name = precision_short_name(prec);
                if weighted {
                    format!("{name} stall-weighted")
                } else {
                    name.to_owned()
                }
            };
            writeln!(
                out,
                "Sampling precision: {} \u{2192} {}",
                short(options.base_precision, options.base_stall_weighted),
                short(options.precision, options.stall_weighted),
            )?;
            writeln!(
                out,
                "Warning: sampling precision changed between base and target; per-instruction deltas may reflect skid differences"
            )?;
        } else if let Some(label) = precision_label(
            options.precision,
            options.exact_ip_samples,
            options.stall_weighted,
        ) {
            writeln!(out, "Sampling precision: {label}")?;
        }
    }
    if let Some(note) = &current.unlined {
        writeln!(out, "Note: {note}")?;
    }

    if let Some(base) = base {
        let base_blocks: BTreeMap<&str, &CodeBlock> = base
            .blocks
            .iter()
            .map(|block| (block.symbol.as_str(), block))
            .collect();
        let renamed_base_blocks: BTreeMap<String, &CodeBlock> = options
            .base_symbol
            .filter(|&sym| sym != name)
            .map(|base_sym| {
                base.blocks
                    .iter()
                    .map(|block| (block.symbol.replacen(base_sym, name, 1), block))
                    .collect()
            })
            .unwrap_or_default();
        let renamed_single_pair = options.base_symbol.is_some_and(|sym| sym != name)
            && current.blocks.len() == 1
            && base.blocks.len() == 1;
        let mut seen = std::collections::BTreeSet::new();
        let mut entries: Vec<(Option<&CodeBlock>, Option<&CodeBlock>)> = Vec::new();

        for block in &current.blocks {
            let matched_base = base_blocks
                .get(block.symbol.as_str())
                .copied()
                .or_else(|| renamed_base_blocks.get(block.symbol.as_str()).copied())
                .or_else(|| renamed_single_pair.then(|| base.blocks.first()).flatten());
            if let Some(base_block) = matched_base {
                seen.insert(base_block.symbol.as_str());
                entries.push((Some(base_block), Some(block)));
            } else {
                seen.insert(block.symbol.as_str());
                entries.push((None, Some(block)));
            }
        }
        for base_block in &base.blocks {
            if !seen.contains(base_block.symbol.as_str()) {
                entries.push((Some(base_block), None));
            }
        }

        let current_inlined = current.inlined_into.is_some();
        let base_inlined = base.inlined_into.is_some();
        entries.sort_by_key(|&(before, after)| {
            let (before_w, before_own) = before.map_or((0, 0), |b| {
                block_target_weights(base_filter_name, base_inlined, b)
            });
            let (after_w, after_own) =
                after.map_or((0, 0), |b| block_target_weights(name, current_inlined, b));
            let start = after.or(before).map_or(u64::MAX, |b| b.start_address);
            (
                std::cmp::Reverse(after_w.max(before_w)),
                std::cmp::Reverse(after_own.abs_diff(before_own)),
                start,
            )
        });

        let after_sym_total = current.blocks.iter().fold(0u64, |acc, b| {
            acc.saturating_add(block_target_weights(name, current_inlined, b).0)
        });
        let before_sym_total = base.blocks.iter().fold(0u64, |acc, b| {
            acc.saturating_add(block_target_weights(base_filter_name, base_inlined, b).0)
        });
        let total_entries = entries.len();
        let mut kept: Vec<(Option<&CodeBlock>, Option<&CodeBlock>)> = Vec::new();
        let mut hidden_by_percent = 0usize;
        for (idx, entry) in entries.into_iter().enumerate() {
            let (before, after) = entry;
            let after_w = after.map_or(0, |b| block_target_weights(name, current_inlined, b).0);
            let before_w = before.map_or(0, |b| {
                block_target_weights(base_filter_name, base_inlined, b).0
            });
            let share = percent(after_w, after_sym_total).max(percent(before_w, before_sym_total));
            if options.min_percent > 0.0 && idx > 0 && share < options.min_percent {
                hidden_by_percent += 1;
            } else {
                kept.push(entry);
            }
        }
        if let Some(limit) = options.limit
            && kept.len() > limit
        {
            kept.truncate(limit);
        }
        let hidden = total_entries.saturating_sub(kept.len());

        for (matched_base, block_opt) in kept {
            match (matched_base, block_opt) {
                (Some(base_block), Some(block)) => {
                    let after_own = block_own(block);
                    let before_own = block_own(base_block);
                    let header_symbol = if base_block.symbol == block.symbol {
                        block.symbol.clone()
                    } else {
                        format!("{} \u{2192} {}", base_block.symbol, block.symbol)
                    };
                    if blocks_match_code(base_block, block) {
                        writeln!(
                            out,
                            "\n<{header_symbol}>: {} \u{2192} {} ({})",
                            weight(before_own.into(), unit, false),
                            weight(after_own.into(), unit, false),
                            relative(before_own, after_own),
                        )?;
                        let costs_by_offset: BTreeMap<u64, (u64, u64)> = base_block
                            .instructions
                            .iter()
                            .map(|instruction| {
                                (
                                    instruction.address.saturating_sub(base_block.start_address),
                                    (instruction.own, instruction.total),
                                )
                            })
                            .collect();
                        write_disassembly_block(
                            name,
                            current.inlined_into.is_some(),
                            block,
                            current.weight,
                            Some(BaseDisassembly {
                                costs_by_offset: &costs_by_offset,
                                unit,
                            }),
                            None,
                            collapse_cold,
                            out,
                        )?;
                    } else {
                        writeln!(
                            out,
                            "\n<{header_symbol}>: {} \u{2192} {} ({}) [machine code changed]",
                            weight(before_own.into(), unit, false),
                            weight(after_own.into(), unit, false),
                            relative(before_own, after_own),
                        )?;
                        writeln!(out, "\nBefore ({}):", base.module)?;
                        write_disassembly_block(
                            base_filter_name,
                            base.inlined_into.is_some(),
                            base_block,
                            base.weight,
                            None,
                            Some(unit),
                            collapse_cold,
                            out,
                        )?;
                        writeln!(out, "\nAfter ({}):", current.module)?;
                        write_disassembly_block(
                            name,
                            current.inlined_into.is_some(),
                            block,
                            current.weight,
                            None,
                            Some(unit),
                            collapse_cold,
                            out,
                        )?;
                    }
                }
                (None, Some(block)) => {
                    let after_own = block_own(block);
                    writeln!(
                        out,
                        "\n<{}>: {} \u{2192} {} (new)",
                        block.symbol,
                        weight(0, unit, false),
                        weight(after_own.into(), unit, false),
                    )?;
                    writeln!(out, "\nAfter ({}):", current.module)?;
                    write_disassembly_block(
                        name,
                        current.inlined_into.is_some(),
                        block,
                        current.weight,
                        None,
                        Some(unit),
                        collapse_cold,
                        out,
                    )?;
                }
                (Some(base_block), None) => {
                    let before_own = block_own(base_block);
                    writeln!(
                        out,
                        "\n<{}>: {} \u{2192} {} (gone)",
                        base_block.symbol,
                        weight(before_own.into(), unit, false),
                        weight(0, unit, false),
                    )?;
                    writeln!(out, "\nBefore ({}):", base.module)?;
                    write_disassembly_block(
                        base_filter_name,
                        base.inlined_into.is_some(),
                        base_block,
                        base.weight,
                        None,
                        Some(unit),
                        collapse_cold,
                        out,
                    )?;
                }
                (None, None) => {}
            }
        }
        write_hidden_blocks_footer(hidden, hidden_by_percent, total_entries, out)?;
    } else {
        let current_inlined = current.inlined_into.is_some();
        let mut ordered: Vec<&CodeBlock> = current.blocks.iter().collect();
        ordered.sort_by_key(|block| {
            let (target_total, target_own) = block_target_weights(name, current_inlined, block);
            (
                std::cmp::Reverse(target_total),
                std::cmp::Reverse(target_own),
                std::cmp::Reverse(block_total(block)),
                block.start_address,
            )
        });
        let symbol_weight = ordered.iter().fold(0u64, |acc, b| {
            acc.saturating_add(block_target_weights(name, current_inlined, b).0)
        });
        let total_blocks = ordered.len();
        let mut kept: Vec<&CodeBlock> = Vec::new();
        let mut hidden_by_percent = 0usize;
        for (idx, block) in ordered.into_iter().enumerate() {
            let block_w = block_target_weights(name, current_inlined, block).0;
            if options.min_percent > 0.0
                && idx > 0
                && percent(block_w, symbol_weight) < options.min_percent
            {
                hidden_by_percent += 1;
            } else {
                kept.push(block);
            }
        }
        if let Some(limit) = options.limit
            && kept.len() > limit
        {
            kept.truncate(limit);
        }
        let hidden = total_blocks.saturating_sub(kept.len());

        for block in kept {
            writeln!(out, "\n<{}>:", block.symbol)?;
            write_disassembly_block(
                name,
                current.inlined_into.is_some(),
                block,
                current.weight,
                None,
                None,
                collapse_cold,
                out,
            )?;
        }
        write_hidden_blocks_footer(hidden, hidden_by_percent, total_blocks, out)?;
    }

    if !current.unplaced.is_empty() {
        writeln!(
            out,
            "\nNote: {} sampled addresses fell outside any named ELF function",
            current.unplaced.len()
        )?;
    }
    Ok(())
}

fn write_hidden_blocks_footer(
    hidden: usize,
    hidden_by_percent: usize,
    total_blocks: usize,
    out: &mut impl Write,
) -> Result<()> {
    if hidden == 0 {
        return Ok(());
    }
    let noun = if hidden == 1 { "block" } else { "blocks" };
    if hidden_by_percent > 0 {
        writeln!(
            out,
            "\n\u{2026} ({hidden} colder {noun} hidden; pass --min-percent 0 to show all)"
        )?;
    } else {
        writeln!(
            out,
            "\n\u{2026} ({hidden} colder {noun} hidden; pass --limit {total_blocks} to show all)"
        )?;
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "renders single or diff instruction block with optional cold-run collapsing"
)]
fn write_disassembly_block(
    name: &str,
    inlined: bool,
    block: &CodeBlock,
    total_weight: u64,
    base: Option<BaseDisassembly<'_>>,
    absolute_unit: Option<&str>,
    collapse_cold: bool,
    out: &mut impl Write,
) -> Result<()> {
    if base.is_some() {
        writeln!(
            out,
            "{:>9} {:>9} {:>10}  {:<18}  instruction",
            "before", "after", "change", "address"
        )?;
    } else if absolute_unit.is_some() {
        writeln!(
            out,
            "{:>9} {:>9}  {:<18}  instruction",
            "own", "total", "address"
        )?;
    } else {
        writeln!(
            out,
            "{:>7} {:>7}  {:<18}  instruction",
            "own", "total", "address"
        )?;
    }

    let filter_inlined = inlined
        && block
            .instructions
            .iter()
            .any(|instruction| instruction.lines.iter().any(|line| line.function == name));

    let visible: Vec<usize> = block
        .instructions
        .iter()
        .enumerate()
        .filter_map(|(index, instruction)| {
            (!filter_inlined || instruction.lines.iter().any(|line| line.function == name))
                .then_some(index)
        })
        .collect();
    let sampled: Vec<bool> = visible
        .iter()
        .map(|&index| {
            let Some(instruction) = block.instructions.get(index) else {
                return false;
            };
            if instruction.own > 0 || instruction.total > 0 {
                return true;
            }
            base.is_some_and(|b| {
                let rel = instruction.address.saturating_sub(block.start_address);
                b.costs_by_offset
                    .get(&rel)
                    .is_some_and(|&(bo, bt)| bo > 0 || bt > 0)
            })
        })
        .collect();
    let keep = visible_instruction_mask(&sampled, collapse_cold);

    let mut last_line: Option<(&str, u32, &str)> = None;
    let mut prev_shown: Option<usize> = None;
    let mut skipped_cold = 0usize;

    for (&index, &shown) in visible.iter().zip(&keep) {
        if !shown {
            skipped_cold += 1;
            continue;
        }
        if skipped_cold > 0 {
            writeln!(out, "  ... ({skipped_cold} instructions, 0%) ...")?;
            skipped_cold = 0;
            last_line = None;
        } else if let Some(prev) = prev_shown
            && index > prev + 1
        {
            writeln!(out, "  ...")?;
            last_line = None;
        }
        prev_shown = Some(index);

        let Some(instruction) = block.instructions.get(index) else {
            continue;
        };
        write_source_header(instruction, &block.symbol, &mut last_line, out)?;
        write_instruction_line(
            instruction,
            block.start_address,
            total_weight,
            base,
            absolute_unit,
            out,
        )?;
    }
    if skipped_cold > 0 {
        writeln!(out, "  ... ({skipped_cold} instructions, 0%) ...")?;
    }

    if let Some(stopped) = &block.stopped {
        writeln!(out, "  ... ({stopped})")?;
    }
    Ok(())
}

fn write_source_header<'a>(
    instruction: &'a InstructionCost,
    block_symbol: &str,
    last_line: &mut Option<(&'a str, u32, &'a str)>,
    out: &mut impl Write,
) -> Result<()> {
    let Some(line) = instruction.lines.first() else {
        return Ok(());
    };
    let Some(file) = line.file.as_deref().filter(|_| line.line > 0) else {
        return Ok(());
    };
    let current = (file, line.line, line.function.as_str());
    if *last_line == Some(current) {
        return Ok(());
    }
    *last_line = Some(current);
    if line.function == block_symbol {
        writeln!(out, "  ; {file}:{}", line.line)?;
    } else {
        writeln!(out, "  ; {file}:{} [{}]", line.line, line.function)?;
    }
    Ok(())
}

fn write_instruction_line(
    instruction: &InstructionCost,
    block_start: u64,
    total_weight: u64,
    base: Option<BaseDisassembly<'_>>,
    absolute_unit: Option<&str>,
    out: &mut impl Write,
) -> Result<()> {
    let text = instruction.text();
    let comment = instruction
        .target
        .as_deref()
        .map_or_else(String::new, |target| format!("  # <{target}>"));

    if let Some(base) = base {
        let rel_offset = instruction.address.saturating_sub(block_start);
        let (base_own, _) = base
            .costs_by_offset
            .get(&rel_offset)
            .copied()
            .unwrap_or_default();
        let (before_col, after_col, delta_col) = if base_own == 0 && instruction.own == 0 {
            (
                "         ".to_owned(),
                "         ".to_owned(),
                "          ".to_owned(),
            )
        } else {
            let delta = i128::from(instruction.own) - i128::from(base_own);
            (
                format!("{:>9}", compact_weight(base_own.into(), base.unit, false)),
                format!(
                    "{:>9}",
                    compact_weight(instruction.own.into(), base.unit, false)
                ),
                format!("{:>10}", compact_weight(delta, base.unit, true)),
            )
        };
        writeln!(
            out,
            "{before_col} {after_col} {delta_col}  {:#018x}  {text}{comment}",
            instruction.address
        )?;
    } else if let Some(unit) = absolute_unit {
        let own_col = if instruction.own > 0 {
            format!("{:>9}", compact_weight(instruction.own.into(), unit, false))
        } else {
            "         ".to_owned()
        };
        let total_col = if instruction.total > 0 {
            format!(
                "{:>9}",
                compact_weight(instruction.total.into(), unit, false)
            )
        } else {
            "         ".to_owned()
        };
        writeln!(
            out,
            "{own_col} {total_col}  {:#018x}  {text}{comment}",
            instruction.address
        )?;
    } else {
        let own_col = if instruction.own > 0 {
            format!("{:6.2}%", percent(instruction.own, total_weight))
        } else {
            "       ".to_owned()
        };
        let total_col = if instruction.total > 0 {
            format!("{:6.2}%", percent(instruction.total, total_weight))
        } else {
            "       ".to_owned()
        };
        writeln!(
            out,
            "{own_col} {total_col}  {:#018x}  {text}{comment}",
            instruction.address
        )?;
    }
    Ok(())
}
