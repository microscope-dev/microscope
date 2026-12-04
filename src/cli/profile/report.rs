use std::collections::BTreeMap;
use std::io::Write;

use anyhow::{Context as _, Result, ensure};
use microscope::profiler::{
    CallTree, CodeBlock, Cost, Costs, DiffTree, Disassembly, Granularity, InstructionCost, Keys,
    Look, NO_KEY, Profile, Query, Side, Source, Transform, diff_costs, diff_trees,
};

pub struct Options<'a> {
    pub tree: bool,
    pub limit: usize,
    pub min_percent: f64,
    pub granularity: Granularity,
    pub source: Source,
    pub look: Look,
    pub focus: Option<&'a str>,

    pub invert: bool,

    pub reshapes: &'a [Reshape],

    pub threads: Option<&'a [u32]>,
    pub base_threads: Option<&'a [u32]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reshape {
    Merge(String),

    Drop(String),

    Collapse(String),

    Cycles,
}

pub fn transforms(keys: &Keys<'_>, reshapes: &[Reshape], base: bool) -> Result<Vec<Transform>> {
    let mut transforms = Vec::new();
    for reshape in reshapes {
        match reshape {
            Reshape::Merge(name) => {
                for key in resolve(keys, name, base)? {
                    transforms.push(Transform::Merge(key));
                }
            }
            Reshape::Drop(name) => {
                for key in resolve(keys, name, base)? {
                    transforms.push(Transform::Drop(key));
                }
            }
            Reshape::Collapse(name) => {
                let resolved = resolve(keys, name, base)?;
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
    let unit = unit(current, options.source);
    if let Some(base) = base {
        ensure!(
            unit == self::unit(base, options.source),
            "cannot compare profiles with different units: after is {unit}, before is {}",
            self::unit(base, options.source)
        );
    }
    if let Some(name) = options.focus {
        return focus(current, base, options, name, out);
    }
    let _span = microscope::span!("report diff");
    let base = base.context("a comparison needs --base FILE")?;
    let keys = current.keys(options.granularity);
    let base_keys = base.keys(options.granularity);
    let query = Query {
        source: options.source,
        look: options.look,
        transforms: transforms(&keys, options.reshapes, false)?,
        threads: options.threads.map(<[u32]>::to_vec),
        ..Query::default()
    };
    let base_query = Query {
        transforms: transforms(&base_keys, options.reshapes, true)
            .context("resolving --base profile")?,
        threads: options.base_threads.map(<[u32]>::to_vec),
        ..query.clone()
    };
    let costs = keys.functions(&query);
    let base_costs = base_keys.functions(&base_query);
    total(base_costs.weight, costs.weight, unit, out)?;
    writeln!(out)?;

    if options.tree {
        let tree = keys.aggregate(&query);
        let base_tree = base_keys.aggregate(&base_query);
        compared_tree((&keys, &tree), (&base_keys, &base_tree), options, unit, out)?;
    } else {
        let mut rows = diff_costs((&keys, &costs), (&base_keys, &base_costs));
        rows.retain(|cost| cost.own > 0 || cost.base_own > 0);
        rows.sort_by_key(|cost| std::cmp::Reverse(cost.own.abs_diff(cost.base_own)));
        writeln!(out, "Own cost (after - before):")?;
        let rows = rows.iter().take(options.limit).map(|cost| {
            (
                comparison(cost.base_own, cost.own, unit).to_vec(),
                on_side(&keys, &base_keys, cost.side).name(cost.key),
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
                    on_side(keys, base_keys, diff.side[node]).name(diff.key[node])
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

fn resolve(keys: &Keys<'_>, name: &str, base: bool) -> Result<Vec<u32>> {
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
    if named.len() > 1 && !keys.same_function(&named) {
        let candidates = named
            .iter()
            .map(|&key| format!("  {}", keys.qualified(key)))
            .collect::<Vec<_>>()
            .join("\n");
        anyhow::bail!(
            "{} things are named {name}; use a more exact name:\n{candidates}",
            named.len()
        );
    }
    Ok(named)
}

struct Butterfly {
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
        total,
        own,
        lines: costs(lines),
        callers: costs(incoming),
        callees: costs(outgoing),
    }
}

fn focus(
    current: &Profile,
    base: Option<&Profile>,
    options: &Options<'_>,
    name: &str,
    out: &mut impl Write,
) -> Result<()> {
    let _span = microscope::span!("report focus");
    let keys = current.keys(options.granularity);
    ensure!(
        options.granularity != Granularity::PhysicalFunction
            || !keys.named(name).is_empty()
            || current.keys(Granularity::Function).named(name).is_empty(),
        "{name} is only ever inlined, so --fold-inlines folds it into its callers; \
         focus on it without --fold-inlines"
    );
    let focused_keys = resolve(&keys, name, false)?;
    let base_keys = base.map(|base| base.keys(options.granularity));
    let base_focused = base_keys
        .as_ref()
        .map(|keys| resolve(keys, name, true))
        .transpose()
        .context("resolving focus in --base profile")?;
    let query = Query {
        source: options.source,
        look: options.look,
        transforms: transforms(&keys, options.reshapes, false)?,
        threads: options.threads.map(<[u32]>::to_vec),
        ..Query::default()
    };
    let base_query = base_keys
        .as_ref()
        .map(|keys| -> Result<Query> {
            Ok(Query {
                transforms: transforms(keys, options.reshapes, true)
                    .context("resolving --base profile")?,
                threads: options.base_threads.map(<[u32]>::to_vec),
                ..query.clone()
            })
        })
        .transpose()?;
    let unit = unit(current, options.source);
    let focused = butterfly(&keys, &query, &focused_keys);
    let before = base_keys
        .as_ref()
        .zip(base_focused.as_deref())
        .zip(base_query.as_ref())
        .map(|((keys, focused), query)| butterfly(keys, query, focused));
    if let Some((base_keys, base_query)) = base_keys.as_ref().zip(base_query.as_ref()) {
        let before = base_keys.functions(base_query).weight;
        total(before, keys.functions(&query).weight, unit, out)?;
    }
    writeln!(out, "Focus: {name}")?;
    if let Some(before) = &before {
        let rows = [
            (before.total, focused.total, "total"),
            (before.own, focused.own, "own"),
        ]
        .map(|(before, after, name)| (comparison(before, after, unit).to_vec(), name.to_owned()));
        table(&COMPARISON, "cost", rows, out)?;
    } else {
        writeln!(out, "Total: {}", weight(focused.total.into(), unit, false))?;
        writeln!(out, "Own: {}", weight(focused.own.into(), unit, false))?;
    }
    if options.tree {
        let mut selected = query;
        selected.transforms.push(Transform::Focus(focused_keys));
        selected.invert = options.invert;
        let tree = keys.aggregate(&selected);
        if let Some(((base_keys, base_focused), mut base_query)) =
            base_keys.as_ref().zip(base_focused).zip(base_query)
        {
            base_query.transforms.push(Transform::Focus(base_focused));
            base_query.invert = options.invert;
            let base_tree = base_keys.aggregate(&base_query);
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

fn focused_tree(
    keys: &Keys<'_>,
    tree: &CallTree,
    options: &Options<'_>,
    unit: &str,
    out: &mut impl Write,
) -> Result<()> {
    if options.invert {
        writeln!(out, "{:>18}  function", "total")?;
    } else {
        writeln!(out, "{:>18} {:>18}  function", "total", "own")?;
    }
    let nodes = tree
        .total
        .iter()
        .zip(&tree.own)
        .zip(&tree.depth)
        .zip(&tree.key);
    for (((&total, &own), &depth), &key) in nodes {
        if percent(total, tree.weight) < options.min_percent {
            continue;
        }
        write!(out, "{:>18}", weight(total.into(), unit, false))?;
        if !options.invert {
            write!(out, " {:>18}", weight(own.into(), unit, false))?;
        }
        writeln!(out, "  {}{}", "  ".repeat(depth as usize), keys.name(key))?;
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
        let mut rows = diff_costs((keys, costs), (base_keys, before));
        rows.sort_by_key(|cost| std::cmp::Reverse(cost.own.abs_diff(cost.base_own)));
        let rows = rows.iter().take(options.limit).map(|cost| {
            (
                comparison(cost.base_own, cost.own, unit).to_vec(),
                on_side(keys, base_keys, cost.side).name(cost.key),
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
                keys.name(cost.key)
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
        format!("{sign}{value} {unit}")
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
        format!("{sign}{abs}")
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
    block.instructions.iter().map(|i| i.own).sum()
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
    out: &mut impl Write,
) -> Result<()> {
    writeln!(out, "Module: {}", current.module)?;
    if let Some(outer) = &current.inlined_into {
        writeln!(out, "Symbol: {name} (inlined into {outer})")?;
    } else {
        writeln!(out, "Symbol: {name}")?;
    }
    if let Some(base) = base {
        total(base.weight, current.weight, unit, out)?;
    } else {
        writeln!(out, "Total: {}", weight(current.weight.into(), unit, false))?;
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
        let mut seen = std::collections::BTreeSet::new();

        for block in &current.blocks {
            seen.insert(block.symbol.as_str());
            let after_own = block_own(block);
            if let Some(&base_block) = base_blocks.get(block.symbol.as_str()) {
                let before_own = block_own(base_block);
                if blocks_match_code(base_block, block) {
                    writeln!(
                        out,
                        "\n<{}>: {} \u{2192} {} ({})",
                        block.symbol,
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
                        out,
                    )?;
                } else {
                    writeln!(
                        out,
                        "\n<{}>: {} \u{2192} {} ({}) [machine code changed]",
                        block.symbol,
                        weight(before_own.into(), unit, false),
                        weight(after_own.into(), unit, false),
                        relative(before_own, after_own),
                    )?;
                    writeln!(out, "\nBefore ({}):", base.module)?;
                    write_disassembly_block(
                        name,
                        base.inlined_into.is_some(),
                        base_block,
                        base.weight,
                        None,
                        Some(unit),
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
                        out,
                    )?;
                }
            } else {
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
                    out,
                )?;
            }
        }

        for base_block in &base.blocks {
            if seen.contains(base_block.symbol.as_str()) {
                continue;
            }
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
                name,
                base.inlined_into.is_some(),
                base_block,
                base.weight,
                None,
                Some(unit),
                out,
            )?;
        }
    } else {
        for block in &current.blocks {
            writeln!(out, "\n<{}>:", block.symbol)?;
            write_disassembly_block(
                name,
                current.inlined_into.is_some(),
                block,
                current.weight,
                None,
                None,
                out,
            )?;
        }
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

fn write_disassembly_block(
    name: &str,
    inlined: bool,
    block: &CodeBlock,
    total_weight: u64,
    base: Option<BaseDisassembly<'_>>,
    absolute_unit: Option<&str>,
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

    let mut last_line: Option<(&str, u32, &str)> = None;
    let mut prev_shown: Option<usize> = None;

    for (index, instruction) in block.instructions.iter().enumerate() {
        if filter_inlined && !instruction.lines.iter().any(|line| line.function == name) {
            continue;
        }
        if let Some(prev) = prev_shown
            && index > prev + 1
        {
            writeln!(out, "  ...")?;
            last_line = None;
        }
        prev_shown = Some(index);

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
