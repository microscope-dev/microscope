//! Benchmark and chunk-bench text formatting helpers for `microscope-tools`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::Result;

use super::{BenchReport, ProgramResult, Provenance};

#[expect(clippy::cast_precision_loss, reason = "reported approximately")]
pub fn bench_text(report: &BenchReport) -> String {
    let mut text = String::new();
    let provenance = &report.provenance;
    let _ = writeln!(
        text,
        "{}{} on {} ({} cpus), kernel {}",
        provenance.commit.get(..12).unwrap_or(&provenance.commit),
        if provenance.dirty { "+dirty" } else { "" },
        provenance.cpu,
        provenance.cpus,
        provenance.kernel
    );
    let _ = writeln!(
        text,
        "{:<34} {:>9} {:>15} {:>9} {:>9} {:>11} {:>10} {:>10} {:>14}",
        "program",
        "size MB",
        "wall ms (spread)",
        "cpu ms",
        "rss MB",
        "allocs",
        "peak MB",
        "kept MB",
        "instructions"
    );

    for program in &report.programs {
        let spread = match (program.wall_ms.first(), program.wall_ms.last()) {
            (Some(low), Some(high)) => format!("{low:.0}-{high:.0}"),
            _ => "-".to_owned(),
        };

        let mb = |bytes: Option<f64>| {
            bytes.map_or_else(|| "-".to_owned(), |bytes| format!("{:.1}", bytes / 1e6))
        };

        let _ = writeln!(
            text,
            "{:<34} {:>9.1} {:>6.1} {:>8} {:>9.1} {:>9} {:>11} {:>10} {:>10} {:>14}{}",
            program.label(),
            program.bytes as f64 / 1e6,
            program.ready_ms_median,
            spread,
            program.cpu_ms_median,
            mb(program.peak_rss_bytes_median.map(|bytes| bytes as f64)),
            program
                .allocations
                .map_or_else(|| "-".to_owned(), |count| count.to_string()),
            mb(program.peak_heap_growth_bytes.map(|bytes| bytes as f64)),
            mb(program.retained_heap_bytes.map(|bytes| bytes as f64)),
            program
                .callgrind_instructions
                .or(program.instructions)
                .map_or_else(|| "-".to_owned(), |count| count.to_string()),
            match &program.outcome {
                Ok(()) => String::new(),
                Err(error) => format!("  FAILED: {error}"),
            }
        );
    }

    text
}

#[expect(clippy::cast_precision_loss, reason = "reported approximately")]
#[expect(clippy::too_many_lines, reason = "one row for each measure")]
pub fn compare_text(base: &BenchReport, new: &BenchReport) -> String {
    let mut text = String::new();
    let comparable = Provenance {
        commit: String::new(),
        dirty: false,
        ..base.provenance.clone()
    } == Provenance {
        commit: String::new(),
        dirty: false,
        ..new.provenance.clone()
    };

    if !comparable {
        let _ = writeln!(
            text,
            "the runs' machines, toolchains, or builds differ, so only deterministic counts compare"
        );
    }

    let base_programs = base
        .programs
        .iter()
        .map(|program| (program.label(), program))
        .collect::<BTreeMap<_, _>>();
    let _ = writeln!(
        text,
        "{:<28} {:<14} {:>14} {:>14} {:>9}",
        "program", "measure", "base", "new", "change"
    );

    for program in &new.programs {
        let label = program.label();
        let Some(before) = base_programs.get(&label) else {
            continue;
        };

        let same_input = before.digest == program.digest;
        let mut row = |measure: &str, old: Option<f64>, now: Option<f64>, noise: f64| {
            let (Some(old), Some(now)) = (old, now) else {
                return;
            };

            let change = if old == 0.0 {
                0.0
            } else {
                (now - old) / old * 100.0
            };

            let flag = if change.abs() <= noise { " ~" } else { "" };
            let _ = writeln!(
                text,
                "{label:<28} {measure:<14} {old:>14.1} {now:>14.1} {change:>+8.1}%{flag}"
            );
        };

        if comparable {
            let spread =
                |result: &ProgramResult| match (result.wall_ms.first(), result.wall_ms.last()) {
                    (Some(low), Some(high)) if *low > 0.0 => (high - low) / low * 100.0,
                    _ => 0.0,
                };
            let noise = spread(before).max(spread(program)).max(3.0);
            row(
                "wall ms",
                Some(before.ready_ms_median),
                Some(program.ready_ms_median),
                noise,
            );
            row(
                "cpu ms",
                Some(before.cpu_ms_median),
                Some(program.cpu_ms_median),
                noise,
            );
            row(
                "rss MB",
                before.peak_rss_bytes_median.map(|bytes| bytes as f64 / 1e6),
                program
                    .peak_rss_bytes_median
                    .map(|bytes| bytes as f64 / 1e6),
                2.0,
            );
        }

        if same_input {
            row(
                "allocations",
                before.allocations.map(|count| count as f64),
                program.allocations.map(|count| count as f64),
                0.0,
            );
            row(
                "kept MB",
                before.retained_heap_bytes.map(|bytes| bytes as f64 / 1e6),
                program.retained_heap_bytes.map(|bytes| bytes as f64 / 1e6),
                0.5,
            );
            row(
                "callgrind Ir",
                before.callgrind_instructions.map(|count| count as f64),
                program.callgrind_instructions.map(|count| count as f64),
                0.1,
            );
        } else {
            let _ = writeln!(
                text,
                "{label:<28} rebuilt since the base: only times compare"
            );
        }
    }

    text
}

pub fn chunk_bench(
    captures: &[PathBuf],
    layouts: &[microscope::tools::chunk_bench::Layout],
    levels: &[i32],
    sections: &[usize],
    json: bool,
) -> Result<()> {
    let mut rows = Vec::new();
    for capture in captures {
        rows.extend(microscope::tools::chunk_bench::measure(
            capture, layouts, levels, sections,
        )?);
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }

    println!(
        "{:<8} {:>5} {:>8} {:>12} {:>12} {:>7} {:>12} {:>10} {:>10}  file",
        "layout", "level", "section", "raw", "compressed", "share", "a day", "enc MB/s", "dec MB/s"
    );
    for row in &rows {
        let day = row
            .per_day()
            .map_or_else(|| "-".to_owned(), |bytes| format!("{:.1} MB", bytes / 1e6));
        println!(
            "{:<8} {:>5} {:>8} {:>12} {:>12} {:>6.1}% {:>12} {:>10.0} {:>10.0}  {}",
            format!("{:?}", row.layout).to_lowercase(),
            row.level,
            row.section,
            row.raw,
            row.compressed,
            row.share() * 100.0,
            day,
            row.encode_mb_per_second(),
            row.decode_mb_per_second(),
            row.file
        );
    }

    Ok(())
}
