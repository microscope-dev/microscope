//! On-demand call-tree diff (`--tree`) and annotated disassembly diff
//! (`--disassemble[=SYMBOL]`) rendering for `microscope bench` and `bench show`.
//!
//! Reuses `crate::cli::profile::report` so terminal output matches
//! `microscope profile --base` verbatim while also providing structured JSON
//! payloads for coding agents and automation.

use std::io::Write;
use std::path::Path;

use anyhow::Result;
use microscope_engine::profiler::{
    Disassembly, Granularity, Look, Profile, Query, SamplingPrecision, Side, Source, diff_trees,
};
use serde::{Deserialize, Serialize};

use crate::cli::profile::report as prof_report;
use crate::present::terminal::{Renderer, Role};

use super::export::RenderOptions;
use super::report::{BenchArtifact, BenchReport, ProfileExplanation};

const DEFAULT_MIN_PERCENT: f64 = 1.0;
const DEFAULT_LIMIT: usize = 25;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallTreeDiffNodeJson {
    pub depth: u32,
    pub function: String,
    pub before_total: u64,
    pub after_total: u64,
    pub delta_total: i128,
    pub before_own: u64,
    pub after_own: u64,
    pub delta_own: i128,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallTreeDiffJson {
    pub available: bool,
    pub unit: String,
    pub min_percent: f64,
    pub nodes: Vec<CallTreeDiffNodeJson>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisasmInstructionJson {
    pub address: String,
    pub text: String,
    pub own: u64,
    pub total: u64,
    pub share_pct: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisasmSideJson {
    pub module: String,
    pub weight: u64,
    pub instructions: Vec<DisasmInstructionJson>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisassemblyDiffJson {
    pub available: bool,
    pub symbol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_symbol: Option<String>,
    pub unit: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<DisasmSideJson>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<DisasmSideJson>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_error: Option<String>,
}

/// Returns `true` when `name` refers to a concrete symbol that can be
/// disassembled (excluding synthetic frames like `[kernel, not sampled]`,
/// `[unknown]`, `<...>`, or raw `0x...` addresses).
#[must_use]
pub fn is_disassemblable_symbol(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with('[') && trimmed.ends_with(']') {
        return false;
    }
    if trimmed.starts_with('<') && trimmed.ends_with('>') {
        return false;
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        && !hex.is_empty()
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return false;
    }
    true
}

/// Picks `(candidate_symbol, optional_base_symbol)` for `--disassemble[=SYMBOL]`.
///
/// When `requested` is `None` or empty, selects the highest-ranked changed
/// disassemblable symbol from `exp.top_changes`.
#[must_use]
pub fn pick_disassemble_target(
    exp: &ProfileExplanation,
    requested: Option<&str>,
) -> Option<(String, Option<String>)> {
    if let Some(sym) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        let base_sym = exp
            .top_changes
            .iter()
            .find(|row| row.function == sym)
            .and_then(|row| row.base_name.clone());
        return Some((sym.to_owned(), base_sym));
    }
    exp.top_changes
        .iter()
        .find(|row| is_disassemblable_symbol(&row.function))
        .map(|row| (row.function.clone(), row.base_name.clone()))
}

fn load_profile_pair(exp: &ProfileExplanation) -> std::result::Result<(Profile, Profile), String> {
    if !exp.available {
        return Err(exp.note.clone());
    }
    let Some(base_path) = exp.baseline_profile.as_deref() else {
        return Err("baseline follow-up profile path not recorded".to_owned());
    };
    let Some(cand_path) = exp.candidate_profile.as_deref() else {
        return Err("candidate follow-up profile path not recorded".to_owned());
    };
    let base = Profile::read(Path::new(base_path))
        .map_err(|err| format!("reading baseline profile {base_path}: {err}"))?
        .profile;
    let cand = Profile::read(Path::new(cand_path))
        .map_err(|err| format!("reading candidate profile {cand_path}: {err}"))?
        .profile;
    Ok((base, cand))
}

fn sampling_precision(profile: &Profile) -> Option<SamplingPrecision> {
    profile
        .setting("precision")
        .and_then(SamplingPrecision::parse_setting)
}

#[expect(clippy::cast_precision_loss, reason = "display percentage")]
pub fn serialize_disassembly(dis: &Disassembly) -> DisasmSideJson {
    let total_weight = dis.weight.max(1) as f64;
    let mut instructions = Vec::new();
    for block in &dis.blocks {
        for inst in &block.instructions {
            let loc = inst.lines.first();
            instructions.push(DisasmInstructionJson {
                address: format!("0x{:x}", inst.address),
                text: inst.text(),
                own: inst.own,
                total: inst.total,
                share_pct: inst.own as f64 * 100.0 / total_weight,
                file: loc.and_then(|l| l.file.clone()),
                line: loc.and_then(|l| (l.line > 0).then_some(l.line)),
            });
        }
    }
    DisasmSideJson {
        module: dis.module.clone(),
        weight: dis.weight,
        instructions,
    }
}

/// Loads `path` and disassembles `symbol` into the shared JSON side payload.
pub fn disassemble_side(path: &Path, symbol: &str) -> std::result::Result<DisasmSideJson, String> {
    let profile = Profile::read(path)
        .map_err(|err| format!("opening {}: {err}", path.display()))?
        .profile;
    let query = Query {
        source: Source::Samples,
        look: Look::Code,
        ..Query::default()
    };
    let dis = profile.disassemble(&query, symbol)?;
    Ok(serialize_disassembly(&dis))
}

/// Renders a hierarchical call-tree diff from the follow-up profiles in text mode.
pub fn write_call_tree_diff(
    exp: Option<&ProfileExplanation>,
    base_name: &str,
    cand_name: &str,
    renderer: &Renderer<'_>,
    out: &mut impl Write,
) -> Result<()> {
    writeln!(out)?;
    writeln!(
        out,
        "{} {}",
        renderer.paint(Role::Command, "Call-tree diff"),
        renderer.paint(Role::Muted, format!("({base_name} -> {cand_name})"))
    )?;
    let Some(exp) = exp else {
        writeln!(
            out,
            "  {}",
            renderer.paint(
                Role::Warning,
                "unavailable (run was recorded without --profile; re-run with --tree or --profile)"
            )
        )?;
        return Ok(());
    };
    let (base, cand) = match load_profile_pair(exp) {
        Ok(pair) => pair,
        Err(reason) => {
            writeln!(
                out,
                "  {}",
                renderer.paint(Role::Warning, format!("unavailable ({reason})"))
            )?;
            return Ok(());
        }
    };
    let opts = prof_report::Options {
        tree: true,
        limit: DEFAULT_LIMIT,
        min_percent: DEFAULT_MIN_PERCENT,
        max_depth: None,
        granularity: Granularity::Function,
        source: Source::Samples,
        look: Look::Code,
        focus: None,
        invert: false,
        reshapes: &[],
        threads: None,
        base_threads: None,
        metric: None,
        event: None,
        base_event: None,
        normalize_symbols: true,
        work: None,
        base_work: None,
        current_run: None,
        base_run: None,
    };
    if let Err(err) = prof_report::write(&cand, Some(&base), &opts, out) {
        writeln!(
            out,
            "  {}",
            renderer.paint(Role::Warning, format!("unavailable ({err:#})"))
        )?;
    }
    Ok(())
}

fn render_disasm_blocks(
    symbol: &str,
    base_symbol: Option<&str>,
    cand: &Profile,
    base: &Profile,
    renderer: &Renderer<'_>,
    out: &mut impl Write,
) -> Result<()> {
    let query = Query {
        source: Source::Samples,
        look: Look::Code,
        ..Query::default()
    };
    let base_sym = base_symbol.unwrap_or(symbol);
    let cand_dis = cand.disassemble(&query, symbol);
    let base_dis = base.disassemble(&query, base_sym);
    let unit = prof_report::event_unit(cand, Source::Samples, None);

    let res = match (cand_dis, base_dis) {
        (Ok(after), Ok(before)) => prof_report::write_disassembly(
            symbol,
            &after,
            Some(&before),
            &unit,
            prof_report::DisassemblyOptions {
                base_symbol,
                precision: sampling_precision(cand),
                base_precision: sampling_precision(base),
                exact_ip_samples: cand.setting("exact ip samples"),
                limit: Some(DEFAULT_LIMIT),
                min_percent: DEFAULT_MIN_PERCENT,
            },
            out,
        ),
        (Ok(after), Err(base_err)) => {
            writeln!(
                out,
                "  {}",
                renderer.paint(
                    Role::Muted,
                    format!(
                        "note: baseline {base_sym} unavailable ({base_err}); showing candidate only"
                    )
                )
            )?;
            prof_report::write_disassembly(
                symbol,
                &after,
                None,
                &unit,
                prof_report::DisassemblyOptions {
                    base_symbol: None,
                    precision: sampling_precision(cand),
                    base_precision: None,
                    exact_ip_samples: cand.setting("exact ip samples"),
                    limit: Some(DEFAULT_LIMIT),
                    min_percent: DEFAULT_MIN_PERCENT,
                },
                out,
            )
        }
        (Err(cand_err), Ok(before)) => {
            writeln!(
                out,
                "  {}",
                renderer.paint(
                    Role::Muted,
                    format!(
                        "note: candidate {symbol} unavailable ({cand_err}); showing baseline only"
                    )
                )
            )?;
            let base_unit = prof_report::event_unit(base, Source::Samples, None);
            prof_report::write_disassembly(
                base_sym,
                &before,
                None,
                &base_unit,
                prof_report::DisassemblyOptions {
                    base_symbol: None,
                    precision: sampling_precision(base),
                    base_precision: None,
                    exact_ip_samples: base.setting("exact ip samples"),
                    limit: Some(DEFAULT_LIMIT),
                    min_percent: DEFAULT_MIN_PERCENT,
                },
                out,
            )
        }
        (Err(cand_err), Err(base_err)) => {
            writeln!(
                out,
                "  {}",
                renderer.paint(
                    Role::Warning,
                    format!("unavailable (baseline: {base_err}; candidate: {cand_err})")
                )
            )?;
            return Ok(());
        }
    };
    if let Err(err) = res {
        writeln!(
            out,
            "  {}",
            renderer.paint(Role::Warning, format!("unavailable ({err:#})"))
        )?;
    }
    Ok(())
}

/// Renders an annotated disassembly diff from the follow-up profiles in text mode.
pub fn write_disassembly_diff(
    exp: Option<&ProfileExplanation>,
    requested_symbol: Option<&str>,
    base_name: &str,
    cand_name: &str,
    renderer: &Renderer<'_>,
    out: &mut impl Write,
) -> Result<()> {
    writeln!(out)?;
    let Some(exp) = exp else {
        writeln!(out, "{}", renderer.paint(Role::Command, "Disassembly diff"))?;
        writeln!(
            out,
            "  {}",
            renderer.paint(
                Role::Warning,
                "unavailable (run was recorded without --profile; re-run with --disassemble or --profile)"
            )
        )?;
        return Ok(());
    };
    let Some((symbol, base_symbol)) = pick_disassemble_target(exp, requested_symbol) else {
        writeln!(out, "{}", renderer.paint(Role::Command, "Disassembly diff"))?;
        writeln!(
            out,
            "  {}",
            renderer.paint(
                Role::Warning,
                "unavailable (no disassemblable symbol found in top changes; pass --disassemble=SYMBOL)"
            )
        )?;
        return Ok(());
    };
    writeln!(
        out,
        "{} {}",
        renderer.paint(Role::Command, format!("Disassembly diff: {symbol}")),
        renderer.paint(Role::Muted, format!("({base_name} -> {cand_name})"))
    )?;
    let (base, cand) = match load_profile_pair(exp) {
        Ok(pair) => pair,
        Err(reason) => {
            writeln!(
                out,
                "  {}",
                renderer.paint(Role::Warning, format!("unavailable ({reason})"))
            )?;
            return Ok(());
        }
    };
    render_disasm_blocks(&symbol, base_symbol.as_deref(), &cand, &base, renderer, out)
}

/// Builds a structured call-tree diff JSON payload from follow-up profiles.
#[expect(clippy::cast_precision_loss, reason = "display percentage threshold")]
#[must_use]
pub fn build_call_tree_diff_json(exp: &ProfileExplanation) -> CallTreeDiffJson {
    let (base, cand) = match load_profile_pair(exp) {
        Ok(pair) => pair,
        Err(reason) => {
            return CallTreeDiffJson {
                available: false,
                unit: exp.unit.clone(),
                min_percent: DEFAULT_MIN_PERCENT,
                nodes: Vec::new(),
                error: Some(reason),
            };
        }
    };
    let query = Query {
        source: Source::Samples,
        look: Look::Code,
        ..Query::default()
    };
    let base_keys = base.keys(Granularity::Function);
    let cand_keys = cand.keys(Granularity::Function);
    let base_tree = base_keys.aggregate(&query);
    let cand_tree = cand_keys.aggregate(&query);
    let diff = diff_trees((&cand_keys, &cand_tree), (&base_keys, &base_tree));
    let unit = prof_report::event_unit(&cand, Source::Samples, None).into_owned();
    let cand_weight = cand_tree.weight.max(1) as f64;
    let base_weight = base_tree.weight.max(1) as f64;

    let mut nodes = Vec::new();
    for idx in 0..diff.len() {
        let Some(&key) = diff.key.get(idx) else {
            continue;
        };
        let Some(&side) = diff.side.get(idx) else {
            continue;
        };
        let depth = diff.depth.get(idx).copied().unwrap_or(0);
        let after_total = diff.total.get(idx).copied().unwrap_or(0);
        let before_total = diff.base_total.get(idx).copied().unwrap_or(0);
        let after_own = diff.own.get(idx).copied().unwrap_or(0);
        let before_own = diff.base_own.get(idx).copied().unwrap_or(0);

        let after_pct = after_total as f64 * 100.0 / cand_weight;
        let before_pct = before_total as f64 * 100.0 / base_weight;
        if after_pct.max(before_pct) < DEFAULT_MIN_PERCENT {
            continue;
        }
        let name = match side {
            Side::Current => cand_keys.exact_name(key),
            Side::Base => base_keys.exact_name(key),
        };
        nodes.push(CallTreeDiffNodeJson {
            depth,
            function: name,
            before_total,
            after_total,
            delta_total: i128::from(after_total) - i128::from(before_total),
            before_own,
            after_own,
            delta_own: i128::from(after_own) - i128::from(before_own),
        });
    }

    CallTreeDiffJson {
        available: true,
        unit,
        min_percent: DEFAULT_MIN_PERCENT,
        nodes,
        error: None,
    }
}

/// Builds a structured disassembly diff JSON payload from follow-up profiles.
#[must_use]
pub fn build_disassembly_diff_json(
    exp: &ProfileExplanation,
    requested_symbol: Option<&str>,
) -> DisassemblyDiffJson {
    let Some((symbol, base_symbol)) = pick_disassemble_target(exp, requested_symbol) else {
        return DisassemblyDiffJson {
            available: false,
            symbol: requested_symbol.unwrap_or("").to_owned(),
            base_symbol: None,
            unit: exp.unit.clone(),
            before: None,
            after: None,
            before_error: Some("no disassemblable symbol found in top changes".to_owned()),
            after_error: Some("no disassemblable symbol found in top changes".to_owned()),
        };
    };
    let (base, cand) = match load_profile_pair(exp) {
        Ok(pair) => pair,
        Err(reason) => {
            return DisassemblyDiffJson {
                available: false,
                symbol,
                base_symbol,
                unit: exp.unit.clone(),
                before: None,
                after: None,
                before_error: Some(reason.clone()),
                after_error: Some(reason),
            };
        }
    };
    let query = Query {
        source: Source::Samples,
        look: Look::Code,
        ..Query::default()
    };
    let base_sym = base_symbol.as_deref().unwrap_or(&symbol);
    let unit = prof_report::event_unit(&cand, Source::Samples, None).into_owned();
    let (before, before_error) = match base.disassemble(&query, base_sym) {
        Ok(d) => (Some(serialize_disassembly(&d)), None),
        Err(e) => (None, Some(e)),
    };
    let (after, after_error) = match cand.disassemble(&query, &symbol) {
        Ok(d) => (Some(serialize_disassembly(&d)), None),
        Err(e) => (None, Some(e)),
    };
    DisassemblyDiffJson {
        available: before.is_some() || after.is_some(),
        symbol,
        base_symbol,
        unit,
        before,
        after,
        before_error,
        after_error,
    }
}

fn enrich_report(report: &mut BenchReport, opts: RenderOptions<'_>) {
    if !opts.tree && opts.disassemble.is_none() {
        return;
    }
    for cand in &mut report.candidates {
        let Some(exp) = cand.profile_explanation.as_mut() else {
            continue;
        };
        if opts.tree {
            exp.call_tree_diff = Some(build_call_tree_diff_json(exp));
        }
        if let Some(sym) = opts.disassemble {
            let requested = (!sym.is_empty()).then_some(sym);
            exp.disassembly_diff = Some(build_disassembly_diff_json(exp, requested));
        }
    }
}

/// Attaches structured call-tree and/or disassembly diffs onto `artifact` when
/// requested for JSON serialization.
pub fn enrich_artifact(artifact: &mut BenchArtifact, opts: RenderOptions<'_>) {
    match artifact {
        BenchArtifact::Single(rep) => enrich_report(rep, opts),
        BenchArtifact::Sweep(sw) => {
            for case in &mut sw.cases {
                enrich_report(&mut case.report, opts);
            }
        }
    }
}
