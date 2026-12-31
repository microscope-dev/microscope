//! Parameter sweep execution (`-L / --param NAME=V1,V2,...`) and paired
//! speedup matrix rendering for `microscope bench`.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

use crate::present::terminal::{Renderer, Role};

use super::args::{BenchArgs, BenchEnvVar};
use super::export::{shell_quote, verdict_role};
use super::report::{
    BENCH_SCHEMA_VERSION, BenchSweepCase, BenchSweepReport, SweepParameter, fmt_ns,
};
use super::runner::execute_bench_in_dir;
use super::stats::Verdict;
use super::store;

/// A single `-L / --param NAME=V1,V2,...` parameter sweep definition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepParam {
    pub name: String,
    pub values: Vec<String>,
}

impl std::str::FromStr for SweepParam {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let Some((name, values_str)) = raw.split_once('=') else {
            return Err(format!(
                "invalid --param {raw:?}: expected NAME=V1,V2,... (for example: `-L size=64,1024,65536`)"
            ));
        };
        let name = name.trim();
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(format!(
                "invalid --param name {name:?}: expected ASCII letters, digits, '_' or '-'"
            ));
        }
        let values: Vec<String> = values_str
            .split(',')
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .collect();
        if values.is_empty() {
            return Err(format!(
                "invalid --param {raw:?}: value list must contain at least one entry"
            ));
        }
        Ok(Self {
            name: name.to_owned(),
            values,
        })
    }
}

/// Computes the Cartesian product of all parameter lists in declaration order.
#[must_use]
pub fn expand_combinations(params: &[SweepParam]) -> Vec<BTreeMap<String, String>> {
    let mut combos = vec![BTreeMap::new()];
    for param in params {
        let mut next = Vec::with_capacity(combos.len() * param.values.len());
        for existing in &combos {
            for val in &param.values {
                let mut cloned = existing.clone();
                cloned.insert(param.name.clone(), val.clone());
                next.push(cloned);
            }
        }
        combos = next;
    }
    combos
}

fn substitute_str(input: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = input.to_owned();
    for (k, v) in vars {
        let needle = format!("{{{k}}}");
        if out.contains(&needle) {
            out = out.replace(&needle, v);
        }
    }
    out
}

fn substitute_path(path: &Path, vars: &BTreeMap<String, String>) -> PathBuf {
    PathBuf::from(substitute_str(&path.to_string_lossy(), vars))
}

fn substitute_env(vars_in: &[BenchEnvVar], params: &BTreeMap<String, String>) -> Vec<BenchEnvVar> {
    vars_in
        .iter()
        .map(|ev| BenchEnvVar {
            key: ev.key.clone(),
            value: substitute_str(&ev.value.to_string_lossy(), params).into(),
        })
        .collect()
}

fn substitute_args(args: &BenchArgs, vars: &BTreeMap<String, String>) -> BenchArgs {
    let mut expanded = args.clone();
    expanded.params.clear();
    expanded.targets = args
        .targets
        .iter()
        .map(|s| substitute_str(s, vars))
        .collect();
    expanded.base = args.base.as_ref().map(|s| substitute_str(s, vars));
    expanded.candidate = args
        .candidate
        .iter()
        .map(|s| substitute_str(s, vars))
        .collect();
    expanded.names = args.names.iter().map(|s| substitute_str(s, vars)).collect();
    expanded.args = args.args.iter().map(|s| substitute_str(s, vars)).collect();
    expanded.cwd = args.cwd.as_ref().map(|p| substitute_path(p, vars));
    expanded.input = args.input.as_ref().map(|p| substitute_path(p, vars));
    expanded.setup = args.setup.as_ref().map(|s| substitute_str(s, vars));
    expanded.prepare = args.prepare.as_ref().map(|s| substitute_str(s, vars));
    expanded.cleanup = args.cleanup.as_ref().map(|s| substitute_str(s, vars));
    expanded.validator = args.validator.as_ref().map(|s| substitute_str(s, vars));
    expanded.workload_label = args
        .workload_label
        .as_ref()
        .map(|s| substitute_str(s, vars));
    expanded.env = substitute_env(&args.env, vars);
    expanded.baseline_env = substitute_env(&args.baseline_env, vars);
    expanded.candidate_env = substitute_env(&args.candidate_env, vars);
    expanded
}

/// Aggregates case verdicts into a single overall sweep verdict.
#[must_use]
pub fn aggregate_sweep_verdict(cases: &[BenchSweepCase]) -> Verdict {
    if cases.is_empty()
        || cases
            .iter()
            .any(|c| c.report.overall_verdict == Verdict::Invalid)
    {
        return Verdict::Invalid;
    }
    if cases
        .iter()
        .any(|c| c.report.overall_verdict == Verdict::Slower)
    {
        return Verdict::Slower;
    }
    if cases
        .iter()
        .any(|c| c.report.overall_verdict == Verdict::Inconclusive)
    {
        return Verdict::Inconclusive;
    }
    if cases
        .iter()
        .all(|c| c.report.overall_verdict == Verdict::Faster)
    {
        return Verdict::Faster;
    }
    Verdict::PracticallyEquivalent
}

/// Executes a `-L / --param` sweep using the default local bench store.
pub fn execute_sweep(args: &BenchArgs) -> Result<BenchSweepReport> {
    execute_sweep_in_store(args, store::bench_runs_root().as_deref())
}

/// Executes a `-L / --param` sweep, optionally persisting `bench.json` (and
/// per-case follow-up `.usprof` files under `case-N/`) into `state_root`.
pub fn execute_sweep_in_store(
    args: &BenchArgs,
    state_root: Option<&Path>,
) -> Result<BenchSweepReport> {
    let combinations = expand_combinations(&args.params);
    let run_dir = state_root.map(store::create_run_dir_in).transpose()?;

    let mut cases = Vec::with_capacity(combinations.len());
    for (idx, combo) in combinations.into_iter().enumerate() {
        let case_index = idx + 1;
        let label = args
            .params
            .iter()
            .filter_map(|p| combo.get(&p.name).map(|v| format!("{}={v}", p.name)))
            .collect::<Vec<_>>()
            .join(", ");
        let mut case_args = substitute_args(args, &combo);
        let case_dir = if let Some(root) = &run_dir {
            let sub = root.join(format!("case-{case_index}"));
            if args.profile_enabled() {
                std::fs::create_dir_all(&sub)
                    .with_context(|| format!("creating sweep case dir {}", sub.display()))?;
            }
            Some(sub)
        } else {
            None
        };
        if let Some(explicit_prof) = args.explicit_profile_dir() {
            case_args.profile = Some(
                explicit_prof
                    .join(format!("case-{case_index}"))
                    .to_string_lossy()
                    .into_owned(),
            );
            case_args.profile_dir = None;
        }
        let report = execute_bench_in_dir(&case_args, case_dir.as_deref(), false)?;
        cases.push(BenchSweepCase {
            case_index,
            parameters: combo,
            label,
            report,
        });
    }

    let overall_verdict = aggregate_sweep_verdict(&cases);
    let report_path = run_dir
        .as_ref()
        .map(|d| d.join("bench.json").to_string_lossy().into_owned());
    let sweep = BenchSweepReport {
        schema_version: BENCH_SCHEMA_VERSION,
        kind: "bench_sweep".to_owned(),
        reader_version: microscope_engine::VERSION.to_owned(),
        reader_build_id: microscope_engine::BUILD_ID.to_owned(),
        parameters: args
            .params
            .iter()
            .map(|p| SweepParameter {
                name: p.name.clone(),
                values: p.values.clone(),
            })
            .collect(),
        cases,
        overall_verdict,
        run_dir: run_dir.as_ref().map(|d| d.to_string_lossy().into_owned()),
        report_path,
    };
    if let Some(dir) = &run_dir {
        let _ = store::write_run_json(dir, &sweep)?;
    }
    Ok(sweep)
}

/// Renders a colored paired speedup matrix for a parameter sweep.
pub fn write_sweep_text_styled(
    sweep: &BenchSweepReport,
    renderer: &Renderer<'_>,
    out: &mut impl Write,
) -> Result<()> {
    writeln!(
        out,
        "{}  {} ({})  [parameter sweep: {} cases]",
        renderer.paint(Role::Command, "Microscope bench"),
        sweep.reader_version,
        renderer.paint(Role::Metadata, &sweep.reader_build_id),
        sweep.cases.len()
    )?;
    if let Some(first) = sweep.cases.first() {
        writeln!(
            out,
            "Baseline          {}",
            renderer.paint(Role::Name, first.report.baseline.display())
        )?;
    }
    writeln!(
        out,
        "Overall decision  {}",
        renderer.paint(
            verdict_role(sweep.overall_verdict),
            sweep.overall_verdict.label()
        )
    )?;
    writeln!(out)?;

    let mut cols: Vec<crate::present::table::Column> = sweep
        .parameters
        .iter()
        .map(|p| crate::present::table::Column::left(p.name.clone()))
        .collect();
    cols.extend([
        crate::present::table::Column::left("Candidate"),
        crate::present::table::Column::right("Paired Wall Δ"),
        crate::present::table::Column::right("95% CI"),
        crate::present::table::Column::right("Baseline"),
        crate::present::table::Column::right("Candidate"),
        crate::present::table::Column::left("Decision"),
    ]);
    let mut table = crate::present::table::Table::new(cols);

    for case in &sweep.cases {
        for cand in &case.report.candidates {
            let s = &cand.stats;
            let mut row: Vec<String> = sweep
                .parameters
                .iter()
                .map(|p| {
                    case.parameters
                        .get(&p.name)
                        .cloned()
                        .unwrap_or_else(|| "—".to_owned())
                })
                .collect();
            let pct_str = s
                .paired_wall_pct_median
                .map_or_else(|| "n/a".to_owned(), |v| format!("{v:+.2}%"));
            let ci_str = s.paired_wall_pct_ci.as_ref().map_or_else(
                || "n/a".to_owned(),
                |ci| format!("[{:+.2}%, {:+.2}%]", ci.low_pct, ci.high_pct),
            );
            let base_w = s
                .baseline_wall
                .as_ref()
                .map_or_else(|| "n/a".to_owned(), |m| fmt_ns(m.median));
            let cand_w = s
                .candidate_wall
                .as_ref()
                .map_or_else(|| "n/a".to_owned(), |m| fmt_ns(m.median));
            row.extend([
                cand.candidate.display().to_owned(),
                pct_str,
                ci_str,
                base_w,
                cand_w,
                s.verdict.label().to_owned(),
            ]);
            table.row(row);
        }
    }
    writeln!(out, "{}", table.render())?;

    if let Some(report_path) = &sweep.report_path {
        let quoted = shell_quote(report_path);
        writeln!(out)?;
        writeln!(out, "{}", renderer.paint(Role::Metadata, "Next steps:"))?;
        writeln!(
            out,
            "  {}",
            renderer.paint(Role::Command, format!("microscope bench show {quoted}"))
        )?;
        writeln!(
            out,
            "  {}",
            renderer.paint(Role::Command, format!("microscope web {quoted}"))
        )?;
    }
    Ok(())
}

/// Renders a GitHub-flavored Markdown paired speedup matrix for a parameter sweep.
pub fn write_sweep_markdown(sweep: &BenchSweepReport, out: &mut impl Write) -> Result<()> {
    writeln!(
        out,
        "## Microscope bench sweep (`{}`, `{}`)",
        sweep.reader_version, sweep.reader_build_id
    )?;
    writeln!(out)?;
    if let Some(first) = sweep.cases.first() {
        writeln!(out, "- **Baseline:** `{}`", first.report.baseline.display())?;
    }
    writeln!(
        out,
        "- **Overall decision:** **{}** ({} cases)",
        sweep.overall_verdict.label(),
        sweep.cases.len()
    )?;
    writeln!(out)?;

    let param_headers: Vec<String> = sweep.parameters.iter().map(|p| p.name.clone()).collect();
    let header_prefix = if param_headers.is_empty() {
        String::new()
    } else {
        format!(" {} |", param_headers.join(" | "))
    };
    let sep_prefix = "| :--- ".repeat(param_headers.len());
    writeln!(
        out,
        "|{header_prefix} Candidate | Paired Wall Δ | 95% CI | Baseline | Candidate | Decision |"
    )?;
    writeln!(
        out,
        "{sep_prefix}| :--- | ---: | ---: | ---: | ---: | :--- |"
    )?;

    for case in &sweep.cases {
        for cand in &case.report.candidates {
            let s = &cand.stats;
            let mut param_cells = String::new();
            for p in &sweep.parameters {
                let v = case.parameters.get(&p.name).map_or("—", String::as_str);
                param_cells.push_str(" `");
                param_cells.push_str(v);
                param_cells.push_str("` |");
            }
            let pct_str = s
                .paired_wall_pct_median
                .map_or_else(|| "n/a".to_owned(), |v| format!("**{v:+.2}%**"));
            let ci_str = s.paired_wall_pct_ci.as_ref().map_or_else(
                || "n/a".to_owned(),
                |ci| format!("[{:+.2}%, {:+.2}%]", ci.low_pct, ci.high_pct),
            );
            let base_w = s
                .baseline_wall
                .as_ref()
                .map_or_else(|| "n/a".to_owned(), |m| fmt_ns(m.median));
            let cand_w = s
                .candidate_wall
                .as_ref()
                .map_or_else(|| "n/a".to_owned(), |m| fmt_ns(m.median));
            writeln!(
                out,
                "|{param_cells} `{}` | {pct_str} | {ci_str} | {base_w} | {cand_w} | **{}** |",
                cand.candidate.display(),
                s.verdict.label()
            )?;
        }
    }
    Ok(())
}
