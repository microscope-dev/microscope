use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Write;

use anyhow::{Context as _, Result, bail, ensure};
pub use microscope_engine::profiler::Metric;
use microscope_engine::profiler::symbol_norm::{
    PairedDiffCost, PairedMatch, grouped_display_name, pair_normalized_diffs, paired_display_name,
};
use microscope_engine::profiler::{
    CallTree, Cost, Costs, DiffTree, Disassembly, Granularity, IBS_STALLS_EVENT, Keys, Look,
    MetricScale as CoreMetricScale, NO_KEY, Profile, ProfileEvent, Query, RunRecord, Side, Source,
    TAGGED_EVENT, Transform, diff_costs, diff_trees,
};

mod format;
pub use format::grouped;
use format::{
    COMPARISON, comparison_with_basis, own_comparison_with_basis, percent, relative, relative_f64,
    table, weight, weight_f64,
};

#[derive(Debug, Clone)]
pub struct MetricScale<'a>(CoreMetricScale<'a>);

impl<'a> std::ops::Deref for MetricScale<'a> {
    type Target = CoreMetricScale<'a>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<'a> MetricScale<'a> {
    pub fn resolve_for_event_with_run(
        profile: &'a Profile,
        source: Source,
        requested: Option<Metric>,
        event: Option<u32>,
        selected_run: Option<&RunRecord>,
    ) -> Result<Self> {
        let native = event_unit(profile, source, event);
        let (denominator, pmu_cycles, pmu_instructions) = if let Some(rec) = selected_run {
            let denom = if event.is_some() {
                super::summary::filtered_event_totals(profile, event, Some(&rec.thread_rows)).1
            } else {
                rec.weight
            };
            if requested == Some(Metric::Cycles) && native != "cycles" && rec.cycles.is_none() {
                bail!(
                    "--metric cycles is unavailable for selected repetition {}: per-run cycles were not recorded (whole-file PMU totals are not substituted)",
                    rec.index
                );
            }
            if requested == Some(Metric::Instructions)
                && native != "instructions"
                && rec.instructions.is_none()
            {
                bail!(
                    "--metric instructions is unavailable for selected repetition {}: per-run instructions were not recorded (whole-file PMU totals are not substituted)",
                    rec.index
                );
            }
            (denom, rec.cycles, rec.instructions)
        } else {
            let denom =
                event.map_or_else(|| profile.total_weight(), |ev| profile.event_totals(ev).1);
            let pmu_cycles = profile
                .setting("pmu cycles")
                .and_then(|v| v.parse::<u64>().ok());
            let pmu_instructions = profile
                .setting("pmu instructions")
                .and_then(|v| v.parse::<u64>().ok());
            (denom, pmu_cycles, pmu_instructions)
        };
        CoreMetricScale::resolve(
            native,
            source,
            requested,
            denominator,
            pmu_cycles,
            pmu_instructions,
        )
        .map(Self)
        .map_err(anyhow::Error::msg)
    }

    pub fn into_owned(self) -> MetricScale<'static> {
        MetricScale(CoreMetricScale {
            unit: Cow::Owned(self.0.unit.into_owned()),
            numerator: self.0.numerator,
            denominator: self.0.denominator,
        })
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
pub fn effective_clock_ghz(profile: &Profile) -> Option<f64> {
    effective_clock_ghz_for_run(profile, None)
}

#[allow(
    dead_code,
    reason = "used by cli/profile.rs; tests/report.rs includes this file directly via #[path]"
)]
#[expect(
    clippy::cast_precision_loss,
    reason = "GHz display needs no more precision than f64's"
)]
pub fn effective_clock_ghz_for_run(
    profile: &Profile,
    selected_run: Option<&RunRecord>,
) -> Option<f64> {
    if profile.setting("weight").unwrap_or("nanoseconds") != "nanoseconds" {
        return None;
    }
    let (cycles, total_ns) = if let Some(rec) = selected_run {
        let cycles = rec.cycles.filter(|&c| c > 0)?;
        let ns = rec.counted_cpu_ns.max(rec.sampled_cpu_ns).max(rec.weight);
        (cycles, ns)
    } else {
        let cycles = profile
            .setting("pmu cycles")
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&c| c > 0)?;
        (cycles, profile.total_weight())
    };
    (total_ns > 0).then(|| cycles as f64 / total_ns as f64)
}

#[allow(
    dead_code,
    reason = "used by cli/profile.rs; tests/report.rs includes this file directly via #[path]"
)]
pub fn format_weight(value: i128, unit: &str, signed: bool) -> String {
    weight(value, unit, signed)
}

#[allow(
    dead_code,
    reason = "used by cli/profile.rs for fractional normalized display"
)]
pub fn format_weight_f64(value: f64, unit: &str, signed: bool) -> String {
    weight_f64(value, unit, signed)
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
    pub work: Option<u64>,
    pub base_work: Option<u64>,
    pub current_run: Option<&'a RunRecord>,
    pub base_run: Option<&'a RunRecord>,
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

/// Fails when the two sides count in different units, naming an event that both recorded.
pub fn ensure_same_unit(
    (current, scale): (&Profile, &MetricScale<'_>),
    (base, base_scale): (&Profile, &MetricScale<'_>),
) -> Result<()> {
    if scale.unit == base_scale.unit {
        return Ok(());
    }

    let before = event_names(base);
    let hint = event_names(current)
        .into_iter()
        .find(|name| before.contains(name))
        .map_or_else(
            || {
                ProfileEvent::from_name(&base_scale.unit).map_or_else(String::new, |event| {
                    format!("; record again with --event {}", event.name())
                })
            },
            |name| format!("; both recorded {name}: add --event {name}"),
        );
    let before_total = weight(base.total_weight().into(), &base_scale.unit, false);
    let after_total = weight(current.total_weight().into(), &scale.unit, false);
    bail!(
        "cannot compare profiles with different units: before is {} ({before_total}), after is {} ({after_total}); raw totals cannot be compared as a percentage{hint}",
        base_scale.unit,
        scale.unit
    )
}

/// The events a profile sampled, without the streams derived from them.
fn event_names(profile: &Profile) -> Vec<String> {
    let events = profile.recorded_events();
    if events.is_empty() {
        // A recording of one event keeps only its unit, which --event also takes.
        return vec![unit(profile, Source::Samples).to_owned()];
    }
    events
        .into_iter()
        .map(|event| event.name)
        .filter(|name| !name.starts_with(TAGGED_EVENT) && name != IBS_STALLS_EVENT)
        .collect()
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
    let scale = MetricScale::resolve_for_event_with_run(
        current,
        options.source,
        options.metric,
        options.event,
        options.current_run,
    )?;
    let base_scale = base
        .map(|base| {
            MetricScale::resolve_for_event_with_run(
                base,
                options.source,
                options.metric,
                options.base_event,
                options.base_run,
            )
            .context("resolving --metric for --base profile")
        })
        .transpose()?;
    if let (Some(base), Some(base_scale)) = (base, &base_scale) {
        ensure_same_unit((current, &scale), (base, base_scale))?;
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
            "Metric: {unit} (per-function values are estimated from sample shares × recorded PMU total)"
        )?;
    }
    let analysis =
        super::diagnostics::ComparisonAnalysis::compute(&super::diagnostics::ComparisonInput {
            base,
            current,
            unit,
            aggregate_before: base_costs.weight,
            aggregate_after: costs.weight,
            source: options.source,
            event: options.event,
            base_event: options.base_event,
            metric: options.metric,
            threads_filtered: options.threads.is_some() && options.current_run.is_none(),
            base_threads_filtered: options.base_threads.is_some() && options.base_run.is_none(),
            base_work: options.base_work,
            current_work: options.work,
            base_run: options.base_run,
            current_run: options.current_run,
        });
    write_comparison_header(&analysis, unit, out)?;
    writeln!(out)?;

    let basis = analysis.basis();
    let suffix = analysis.normalization.table_suffix();

    if options.tree {
        let mut tree = keys.aggregate(&query);
        let mut base_tree = base_keys.aggregate(&base_query);
        scale.scale_tree(&mut tree);
        base_scale.scale_tree(&mut base_tree);
        compared_tree(
            (&keys, &tree),
            (&base_keys, &base_tree),
            options,
            unit,
            basis,
            suffix,
            out,
        )?;
    } else {
        let rows = sorted_diff_rows_with_basis(
            (&keys, &costs),
            (&base_keys, &base_costs),
            options.normalize_symbols,
            basis,
        );
        writeln!(out, "Own cost{suffix} (after - before):")?;
        let rows = rows.iter().take(options.limit).map(|row| {
            let label = display_diff_row(&keys, &base_keys, row);
            (
                own_comparison_with_basis(&row.cost, unit, basis).to_vec(),
                label,
            )
        });
        table(&COMPARISON, "function", rows, out)?;
    }
    Ok(())
}

pub(super) fn total(before: u64, after: u64, unit: &str, out: &mut impl Write) -> Result<()> {
    writeln!(
        out,
        "Total: {} → {} ({})",
        weight(before.into(), unit, false),
        weight(after.into(), unit, false),
        relative(before, after)
    )?;
    Ok(())
}

fn write_comparison_header(
    analysis: &super::diagnostics::ComparisonAnalysis,
    unit: &str,
    out: &mut impl Write,
) -> Result<()> {
    if analysis.base_selected_iteration.is_some() || analysis.current_selected_iteration.is_some() {
        let side_desc =
            |sel: Option<u32>, file_runs: Option<usize>, eff_runs: usize| match (sel, file_runs) {
                (Some(idx), Some(total)) => format!("run {idx} of {total} (1 observation)"),
                (Some(idx), None) => format!("run {idx} (1 observation)"),
                (None, _) if eff_runs == 1 => "1 run".to_owned(),
                (None, _) => format!("all {eff_runs} runs"),
            };
        writeln!(
            out,
            "Selected population: before {}, after {}.",
            side_desc(
                analysis.base_selected_iteration,
                analysis.base_source_file_runs,
                analysis.base_runs,
            ),
            side_desc(
                analysis.current_selected_iteration,
                analysis.current_source_file_runs,
                analysis.current_runs,
            ),
        )?;
    }
    match analysis.normalization {
        super::diagnostics::NormalizationKind::PerRun => {
            writeln!(
                out,
                "Per run (before: {} runs, after: {} runs): {} → {} ({})",
                analysis.base_runs,
                analysis.current_runs,
                weight_f64(analysis.normalized_before, unit, false),
                weight_f64(analysis.normalized_after, unit, false),
                relative_f64(analysis.normalized_before, analysis.normalized_after)
            )?;
            writeln!(
                out,
                "Aggregate total: {} → {} ({})",
                weight(analysis.aggregate_before.into(), unit, false),
                weight(analysis.aggregate_after.into(), unit, false),
                relative(analysis.aggregate_before, analysis.aggregate_after)
            )?;
        }
        super::diagnostics::NormalizationKind::PerWorkUnit => {
            writeln!(
                out,
                "Per unit of work (before: {}, after: {}): {} → {} ({})",
                analysis.base_work.unwrap_or(1),
                analysis.current_work.unwrap_or(1),
                weight_f64(analysis.normalized_before, unit, false),
                weight_f64(analysis.normalized_after, unit, false),
                relative_f64(analysis.normalized_before, analysis.normalized_after)
            )?;
            writeln!(
                out,
                "Aggregate total: {} → {} ({})",
                weight(analysis.aggregate_before.into(), unit, false),
                weight(analysis.aggregate_after.into(), unit, false),
                relative(analysis.aggregate_before, analysis.aggregate_after)
            )?;
        }
        super::diagnostics::NormalizationKind::Aggregate => {
            total(
                analysis.aggregate_before,
                analysis.aggregate_after,
                unit,
                out,
            )?;
        }
    }

    if let Some(spread_line) = analysis.format_spread_line() {
        writeln!(out, "{spread_line}")?;
    } else if analysis.normalization == super::diagnostics::NormalizationKind::Aggregate
        && (analysis.base_runs > 1 || analysis.current_runs > 1)
    {
        writeln!(
            out,
            "Runs: before {} runs, after {} runs.",
            analysis.base_runs, analysis.current_runs
        )?;
    }

    for diag in &analysis.diagnostics {
        writeln!(out, "{}", diag.message)?;
    }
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
    basis: super::diagnostics::NormalizationBasis,
    suffix: &str,
    out: &mut impl Write,
) -> Result<()> {
    let diff = diff_trees((keys, tree), (base_keys, base_tree));
    let rows = tree_order_with_basis(&diff, basis)
        .into_iter()
        .filter_map(|node| {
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
                    comparison_with_basis(diff.base_total[node], diff.total[node], unit, basis);
                let [own_before, own_after, own_change, _] =
                    comparison_with_basis(diff.base_own[node], diff.own[node], unit, basis);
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
        "Total cost{suffix} through each path, then own cost (after - before):"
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
    let comparison_analysis = base.zip(before.as_ref()).map(|(base_profile, before_bf)| {
        super::diagnostics::ComparisonAnalysis::compute(&super::diagnostics::ComparisonInput {
            base: base_profile,
            current,
            unit,
            aggregate_before: before_bf.profile_total,
            aggregate_after: profile_total,
            source: options.source,
            event: options.event,
            base_event: options.base_event,
            metric: options.metric,
            threads_filtered: options.threads.is_some() && options.current_run.is_none(),
            base_threads_filtered: options.base_threads.is_some() && options.base_run.is_none(),
            base_work: options.base_work,
            current_work: options.work,
            base_run: options.base_run,
            current_run: options.current_run,
        })
    });
    let basis = comparison_analysis.as_ref().map_or(
        super::diagnostics::NormalizationBasis {
            kind: super::diagnostics::NormalizationKind::Aggregate,
            base_divisor: 1,
            current_divisor: 1,
        },
        super::diagnostics::ComparisonAnalysis::basis,
    );
    let suffix = basis.kind.table_suffix();
    if let Some(analysis) = &comparison_analysis {
        write_comparison_header(analysis, unit, out)?;
        writeln!(out)?;
    }
    writeln!(out, "Focus: {name}")?;
    if let Some(&first_key) = focused_keys.first()
        && let Some(group) = keys.alias_group(first_key)
    {
        writeln!(
            out,
            "Note: {} shares machine code ({:#x}..{:#x} in {}) with {}; \
             samples cannot distinguish which alias callers intended (cost is counted once, never split).",
            group.primary,
            group.start,
            group.end,
            group.module,
            group.aliases.join(", ")
        )?;
    }
    if let Some(before) = &before {
        let rows = [
            (before.total, focused.total, "total"),
            (before.own, focused.own, "own"),
        ]
        .map(|(before, after, name)| {
            (
                comparison_with_basis(before, after, unit, basis).to_vec(),
                format!("{name}{suffix}"),
            )
        });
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
            return compared_tree(
                (&keys, &tree),
                (base_keys, &base_tree),
                options,
                unit,
                basis,
                suffix,
                out,
            );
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
            basis,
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
    basis: super::diagnostics::NormalizationBasis,
    out: &mut impl Write,
) -> Result<()> {
    let suffix = basis.kind.table_suffix();
    if multi_line {
        writeln!(out, "Lines (own{suffix}):")?;
        relations(
            (keys, &focused.lines),
            base.map(|(keys, before)| (keys, &before.lines)),
            options,
            unit,
            basis,
            out,
        )?;
    }
    writeln!(out, "Callers (outermost occurrence{suffix}):")?;
    relations(
        (keys, &focused.callers),
        base.map(|(keys, before)| (keys, &before.callers)),
        options,
        unit,
        basis,
        out,
    )?;
    if base.is_none() && focused.callers.rows.len() == 1 {
        writeln!(
            out,
            "  (its only caller; add --tree --invert to see the callers above it)"
        )?;
    }
    writeln!(out, "Callees (outermost occurrence{suffix}):")?;
    relations(
        (keys, &focused.callees),
        base.map(|(keys, before)| (keys, &before.callees)),
        options,
        unit,
        basis,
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
    basis: super::diagnostics::NormalizationBasis,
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
        rows.sort_by(|a, b| {
            let da = (super::diagnostics::NormalizationBasis::divide_f64(
                a.cost.own,
                basis.current_divisor,
            ) - super::diagnostics::NormalizationBasis::divide_f64(
                a.cost.base_own,
                basis.base_divisor,
            ))
            .abs();
            let db = (super::diagnostics::NormalizationBasis::divide_f64(
                b.cost.own,
                basis.current_divisor,
            ) - super::diagnostics::NormalizationBasis::divide_f64(
                b.cost.base_own,
                basis.base_divisor,
            ))
            .abs();
            db.total_cmp(&da).then_with(|| b.cost.own.cmp(&a.cost.own))
        });
        let rows = rows.iter().take(options.limit).map(|row| {
            let label = display_diff_row(keys, base_keys, row);
            (
                own_comparison_with_basis(&row.cost, unit, basis).to_vec(),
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

pub fn event_unit(profile: &Profile, source: Source, event: Option<u32>) -> Cow<'_, str> {
    if source == Source::Samples
        && let Some(ev) = event
        && let Some(info) = profile
            .recorded_events()
            .into_iter()
            .find(|info| info.index == ev)
    {
        Cow::Owned(info.unit)
    } else {
        Cow::Borrowed(unit(profile, source))
    }
}

pub fn sorted_diff_rows_with_basis(
    current: (&Keys<'_>, &Costs),
    base: (&Keys<'_>, &Costs),
    normalize_symbols: bool,
    basis: super::diagnostics::NormalizationBasis,
) -> Vec<PairedDiffCost> {
    let mut rows = pair_normalized_diffs(
        diff_costs(current, base),
        current.0,
        base.0,
        normalize_symbols,
    );
    rows.retain(|row| row.cost.own > 0 || row.cost.base_own > 0);
    rows.sort_by(|a, b| {
        let da =
            (super::diagnostics::NormalizationBasis::divide_f64(a.cost.own, basis.current_divisor)
                - super::diagnostics::NormalizationBasis::divide_f64(
                    a.cost.base_own,
                    basis.base_divisor,
                ))
            .abs();
        let db =
            (super::diagnostics::NormalizationBasis::divide_f64(b.cost.own, basis.current_divisor)
                - super::diagnostics::NormalizationBasis::divide_f64(
                    b.cost.base_own,
                    basis.base_divisor,
                ))
            .abs();
        db.total_cmp(&da).then_with(|| {
            let na = super::diagnostics::NormalizationBasis::divide_f64(
                a.cost.own,
                basis.current_divisor,
            );
            let nb = super::diagnostics::NormalizationBasis::divide_f64(
                b.cost.own,
                basis.current_divisor,
            );
            nb.total_cmp(&na)
        })
    });
    rows
}

#[allow(dead_code, reason = "unnormalized convenience wrapper")]
pub fn sorted_diff_rows(
    current: (&Keys<'_>, &Costs),
    base: (&Keys<'_>, &Costs),
    normalize_symbols: bool,
) -> Vec<PairedDiffCost> {
    sorted_diff_rows_with_basis(
        current,
        base,
        normalize_symbols,
        super::diagnostics::NormalizationBasis {
            kind: super::diagnostics::NormalizationKind::Aggregate,
            base_divisor: 1,
            current_divisor: 1,
        },
    )
}

fn unit(profile: &Profile, source: Source) -> &str {
    match source {
        Source::Waits => "nanoseconds",
        Source::Samples => profile.setting("weight").unwrap_or("nanoseconds"),
    }
}

const fn on_side<'a, 'b>(current: &'a Keys<'b>, base: &'a Keys<'b>, side: Side) -> &'a Keys<'b> {
    match side {
        Side::Current => current,
        Side::Base => base,
    }
}

fn display_diff_row(keys: &Keys<'_>, base_keys: &Keys<'_>, row: &PairedDiffCost) -> String {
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
    clippy::indexing_slicing,
    reason = "a tree has one entry per node in each column, and its links name its own nodes"
)]
fn tree_order_with_basis(
    tree: &DiffTree,
    basis: super::diagnostics::NormalizationBasis,
) -> Vec<usize> {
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
        siblings.sort_by(|&a, &b| {
            let da = (super::diagnostics::NormalizationBasis::divide_f64(
                tree.total[a],
                basis.current_divisor,
            ) - super::diagnostics::NormalizationBasis::divide_f64(
                tree.base_total[a],
                basis.base_divisor,
            ))
            .abs();
            let db = (super::diagnostics::NormalizationBasis::divide_f64(
                tree.total[b],
                basis.current_divisor,
            ) - super::diagnostics::NormalizationBasis::divide_f64(
                tree.base_total[b],
                basis.base_divisor,
            ))
            .abs();
            db.total_cmp(&da).then_with(|| a.cmp(&b))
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

mod disassembly;
pub use disassembly::{DisassemblyOptions, write_disassembly};
