use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use aws_lc_rs::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};

#[derive(clap::Args)]
pub struct Args {
    /// The immutable Nix corpus, not locally built test fixtures.
    #[arg(long)]
    corpus: PathBuf,

    /// Reviewed input hashes and absolute resource ceilings.
    #[arg(long)]
    budgets: PathBuf,

    /// Save the measurements, including provenance, as JSON.
    #[arg(long)]
    out: Option<PathBuf>,

    /// Rewrite the budgets from this corpus instead of checking against them.
    #[arg(long)]
    update: bool,
}

/// Budgets sit this many percent above measured usage, so small allocator
/// noise between toolchain-identical runs never trips the gate.
const HEADROOM_PERCENT: u64 = 5;
/// Rounding keeps regenerated budgets stable and their diffs readable.
const ALLOCATIONS_STEP: u64 = 1_000;
const BYTES_STEP: u64 = 100_000;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Budgets {
    schema: u32,
    measurement: String,
    workloads: BTreeMap<String, Budget>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Budget {
    sha256: String,
    allocations: u64,
    allocated_bytes: u64,
}

#[derive(Serialize)]
struct Report {
    schema: u32,
    measurement: String,
    provenance: super::Provenance,
    workloads: BTreeMap<String, Usage>,
}

#[derive(Clone, Serialize)]
struct Usage {
    sha256: String,
    allocations: Option<u64>,
    allocated_bytes: Option<u64>,
}

fn configuration() -> String {
    format!(
        "cold-load/jobs=1/system-alloc={}/debug-assertions={}",
        cfg!(feature = "system-alloc"),
        cfg!(debug_assertions)
    )
}

fn check_inputs(budgets: &Budgets, report: &Report) -> Result<()> {
    ensure!(
        budgets.schema == 1 && report.schema == 1 && budgets.measurement == report.measurement,
        "input/configuration mismatch: expected schema {} and {:?}, got schema {} and {:?}",
        budgets.schema,
        budgets.measurement,
        report.schema,
        report.measurement
    );
    ensure!(
        !budgets.workloads.is_empty(),
        "input/configuration mismatch: smoke budgets contain no workloads"
    );
    ensure!(
        report.workloads.keys().eq(budgets.workloads.keys()),
        "input/configuration mismatch: expected workloads {:?}, got {:?}",
        budgets.workloads.keys().collect::<Vec<_>>(),
        report.workloads.keys().collect::<Vec<_>>()
    );
    for (name, usage) in &report.workloads {
        let expected = budgets
            .workloads
            .get(name)
            .with_context(|| format!("the budgets have no workload {name}"))?;
        ensure!(
            usage.sha256 == expected.sha256,
            "input/configuration mismatch: {name} SHA-256 is {}, expected {}; if the corpus change is intended, run `just tool bench-smoke --update`",
            usage.sha256,
            expected.sha256
        );
    }
    Ok(())
}

fn check(budgets: &Budgets, report: &Report) -> Result<()> {
    check_inputs(budgets, report)?;
    for (name, usage) in &report.workloads {
        let budget = budgets
            .workloads
            .get(name)
            .with_context(|| format!("the budgets have no workload {name}"))?;
        for (metric, actual, limit) in [
            ("allocations", usage.allocations, budget.allocations),
            (
                "allocated bytes",
                usage.allocated_bytes,
                budget.allocated_bytes,
            ),
        ] {
            let actual = actual
                .with_context(|| format!("invalid measurement: {name} has no {metric} counter"))?;
            ensure!(
                actual <= limit,
                "resource regression: {name} used {actual} {metric}, budget {limit}"
            );
        }
    }
    Ok(())
}

fn inputs(corpus: &Path) -> Result<BTreeMap<String, Usage>> {
    std::fs::read_dir(corpus)
        .with_context(|| {
            format!(
                "input/configuration mismatch: cannot read {}",
                corpus.display()
            )
        })?
        .map(|entry| {
            let entry = entry?;
            let name = entry.file_name().into_string().map_err(|_| {
                anyhow::anyhow!("input/configuration mismatch: non-UTF-8 corpus name")
            })?;
            let bytes = std::fs::read(entry.path())?;
            let mut hex = String::with_capacity(64);
            for byte in digest(&SHA256, &bytes).as_ref() {
                write!(hex, "{byte:02x}")?;
            }
            Ok((
                name,
                Usage {
                    sha256: hex,
                    allocations: None,
                    allocated_bytes: None,
                },
            ))
        })
        .collect()
}

/// Budgets for exactly this report: same corpus hashes, usage plus headroom.
fn budgets_for(report: &Report) -> Result<Budgets> {
    const fn ceiling(used: u64, step: u64) -> u64 {
        (used + used * HEADROOM_PERCENT / 100).div_ceil(step) * step
    }
    let workloads = report
        .workloads
        .iter()
        .map(|(name, usage)| {
            let (Some(allocations), Some(bytes)) = (usage.allocations, usage.allocated_bytes)
            else {
                anyhow::bail!("invalid measurement: {name} has no allocation counters");
            };
            Ok((
                name.clone(),
                Budget {
                    sha256: usage.sha256.clone(),
                    allocations: ceiling(allocations, ALLOCATIONS_STEP),
                    allocated_bytes: ceiling(bytes, BYTES_STEP),
                },
            ))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    ensure!(
        !workloads.is_empty(),
        "input/configuration mismatch: the corpus contains no workloads"
    );
    Ok(Budgets {
        schema: report.schema,
        measurement: report.measurement.clone(),
        workloads,
    })
}

pub fn run(args: &Args) -> Result<bool> {
    let mut report = Report {
        schema: 1,
        measurement: configuration(),
        provenance: super::provenance(),
        workloads: inputs(&args.corpus)?,
    };
    // Check inputs before measuring so a stale corpus fails fast.
    let budgets = if args.update {
        None
    } else {
        let budgets: Budgets = serde_json::from_slice(&std::fs::read(&args.budgets)?)
            .context("input/configuration mismatch: invalid smoke budgets")?;
        check_inputs(&budgets, &report)?;
        Some(budgets)
    };
    for (name, usage) in &mut report.workloads {
        let measured = super::load_once(&args.corpus.join(name), 1, false)?;
        usage.allocations = measured.report.summary.allocations;
        usage.allocated_bytes = measured.report.summary.allocated_bytes;
    }

    if let Some(out) = &args.out {
        std::fs::write(out, serde_json::to_string_pretty(&report)?)?;
    }
    for (name, usage) in &report.workloads {
        if let (Some(allocations), Some(bytes)) = (usage.allocations, usage.allocated_bytes) {
            println!("{name}: {allocations} allocations, {bytes} allocated bytes");
        } else {
            println!("{name}: allocation counters unavailable");
        }
    }
    let Some(budgets) = budgets else {
        let budgets = budgets_for(&report)?;
        std::fs::write(
            &args.budgets,
            serde_json::to_string_pretty(&budgets)? + "\n",
        )?;
        println!("wrote {}", args.budgets.display());
        return Ok(true);
    };
    check(&budgets, &report)?;
    println!("smoke resource budgets passed");
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case() -> (Budgets, Report) {
        let budgets = Budgets {
            schema: 1,
            measurement: "test contract".into(),
            workloads: BTreeMap::from([(
                "sample".into(),
                Budget {
                    sha256: "immutable input".into(),
                    allocations: 120,
                    allocated_bytes: 18_000,
                },
            )]),
        };
        let report = Report {
            schema: 1,
            measurement: "test contract".into(),
            provenance: super::super::provenance(),
            workloads: BTreeMap::from([(
                "sample".into(),
                Usage {
                    sha256: "immutable input".into(),
                    allocations: Some(119),
                    allocated_bytes: Some(17_999),
                },
            )]),
        };
        (budgets, report)
    }

    #[test]
    fn resource_ceilings_allow_headroom_but_catch_more_blocks_and_larger_blocks() {
        let (budgets, mut report) = case();
        assert!(check(&budgets, &report).is_ok());
        let usage = report.workloads.get_mut("sample").unwrap();
        usage.allocations = Some(120);
        usage.allocated_bytes = Some(18_000);
        assert!(
            check(&budgets, &report).is_ok(),
            "the ceilings are inclusive"
        );

        report.workloads.get_mut("sample").unwrap().allocations = Some(121);
        assert!(
            check(&budgets, &report).is_err(),
            "one block over the budget"
        );
        let usage = report.workloads.get_mut("sample").unwrap();
        usage.allocations = Some(20);
        usage.allocated_bytes = Some(18_001);
        assert!(check(&budgets, &report).is_err(), "fewer but larger blocks");
    }

    #[test]
    fn regenerated_budgets_pass_their_own_report_and_are_stable() {
        let (_, mut report) = case();
        let usage = report.workloads.get_mut("sample").unwrap();
        usage.allocations = Some(307_964);
        usage.allocated_bytes = Some(101_478_636);
        let budgets = budgets_for(&report).unwrap();
        let budget = &budgets.workloads["sample"];
        assert_eq!(budget.sha256, "immutable input");
        assert_eq!(budget.allocations, 324_000);
        assert_eq!(budget.allocated_bytes, 106_600_000);
        check(&budgets, &report).unwrap();

        let again = budgets_for(&report).unwrap();
        assert_eq!(
            serde_json::to_string(&budgets).unwrap(),
            serde_json::to_string(&again).unwrap()
        );

        report.workloads.get_mut("sample").unwrap().allocations = None;
        assert!(budgets_for(&report).is_err(), "no counters, no budget");
        report.workloads.clear();
        assert!(
            budgets_for(&report).is_err(),
            "an empty gate proves nothing"
        );
    }

    #[test]
    fn missing_counters_and_incomplete_runs_are_not_improvements() {
        let (budgets, mut report) = case();
        let original = report.workloads["sample"].clone();
        report.workloads.get_mut("sample").unwrap().allocations = None;
        assert!(check(&budgets, &report).is_err());
        report.workloads.insert("sample".into(), original);
        report.workloads.get_mut("sample").unwrap().allocated_bytes = None;
        assert!(check(&budgets, &report).is_err());
        report.workloads.clear();
        assert!(check(&budgets, &report).is_err());
        let empty = Budgets {
            workloads: BTreeMap::new(),
            ..budgets
        };
        assert!(
            check(&empty, &report).is_err(),
            "an empty gate proves nothing"
        );
    }

    #[test]
    fn changed_inputs_extra_workloads_and_incompatible_contracts_fail() {
        let (budgets, mut report) = case();
        report.workloads.get_mut("sample").unwrap().sha256 = "changed bytes".into();
        assert!(check(&budgets, &report).is_err());
        report.workloads.get_mut("sample").unwrap().sha256 = "immutable input".into();
        report
            .workloads
            .insert("unexpected".into(), report.workloads["sample"].clone());
        assert!(check(&budgets, &report).is_err());
        report.workloads.remove("unexpected");
        report.measurement = "other allocator or workers".into();
        assert!(check(&budgets, &report).is_err());
        report.measurement = "test contract".into();
        report.schema = 2;
        assert!(check(&budgets, &report).is_err());
    }
}
