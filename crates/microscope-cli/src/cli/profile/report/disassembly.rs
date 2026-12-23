use std::collections::BTreeMap;
use std::io::Write;

use anyhow::{Result, ensure};
use microscope_engine::profiler::{
    CodeBlock, Disassembly, InstructionCost, InstructionWeights, SamplingPrecision,
};

use super::{grouped, percent, relative, total, weight};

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
/// `inlined` is true and line info is present (returning `(0, 0)` if lined
/// instructions contain no match), falling back to the full block only when
/// line info is unavailable.
fn block_target_weights(name: &str, inlined: bool, block: &CodeBlock) -> (u64, u64) {
    if inlined {
        let mut has_lines = false;
        let mut matched = false;
        let mut total = 0u64;
        let mut own = 0u64;
        for instr in &block.instructions {
            if !instr.lines.is_empty() {
                has_lines = true;
            }
            if instr.lines.iter().any(|line| line.function == name) {
                matched = true;
                total = total.saturating_add(instr.total);
                own = own.saturating_add(instr.own);
            }
        }
        if matched {
            return (if total > 0 { total } else { own }, own);
        }
        if has_lines {
            return (0, 0);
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
    pub precision: Option<SamplingPrecision>,
    pub base_precision: Option<SamplingPrecision>,
    pub exact_ip_samples: Option<&'a str>,
    /// When the event that weighs the instructions was switched off.
    pub helper_stopped: Option<std::time::Duration>,
    pub limit: Option<usize>,
    pub min_percent: f64,
}

fn precision_label(
    precision: Option<SamplingPrecision>,
    exact_ip_samples: Option<&str>,
    weights: InstructionWeights,
) -> Option<String> {
    use microscope_engine::profiler::PreciseLevel;
    if weights == InstructionWeights::Interrupted {
        return Some(
            "imprecise (none of the instructions sampled precisely are this function's)".to_owned(),
        );
    }
    let text = match precision {
        Some(SamplingPrecision::Exact) => return None,
        _ if weights == InstructionWeights::Previous => {
            "software timer (each sample counts for the instruction before the interrupted one, which the processor waited for)"
                .to_owned()
        }
        _ if weights == InstructionWeights::Stalls => exact_ip_samples.map_or_else(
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

fn precision_short_name(precision: Option<SamplingPrecision>) -> &'static str {
    precision.map_or("unknown", SamplingPrecision::as_setting)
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
                || base.is_some_and(|base| base.weights != current.weights));
        if attribution_changed {
            let short = |precision, weights| {
                let name = precision_short_name(precision);
                match weights {
                    InstructionWeights::Sampled | InstructionWeights::Previous => name.to_owned(),
                    InstructionWeights::Stalls => format!("{name} stall-weighted"),
                    InstructionWeights::Interrupted => {
                        SamplingPrecision::Imprecise.as_setting().to_owned()
                    }
                }
            };
            let base_weights = base.map_or(current.weights, |base| base.weights);
            writeln!(
                out,
                "Sampling precision: {} \u{2192} {}",
                short(options.base_precision, base_weights),
                short(options.precision, current.weights),
            )?;
            writeln!(
                out,
                "Warning: sampling precision changed between base and target; per-instruction deltas may reflect skid differences"
            )?;
        } else if let Some(label) =
            precision_label(options.precision, options.exact_ip_samples, current.weights)
        {
            writeln!(out, "Sampling precision: {label}")?;
        }
    }
    if let Some(after) = options.helper_stopped {
        writeln!(
            out,
            "Note: cycles sampling stopped after {} ms because the machine was busy; \
             instruction weights are less exact",
            after.as_millis()
        )?;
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
