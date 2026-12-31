//! Paired benchmark workflow (`microscope bench`).

mod args;
mod export;
mod followup;
mod hooks;
pub mod inspect;
#[cfg(test)]
mod integration_tests;
mod progress;
pub mod report;
mod runner;
pub mod show;
mod stats;
mod store;
mod sweep;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::process::ExitCode;

use crate::present::terminal::ColorChoice;

pub use args::{BenchArgs, BenchCommand};

use report::BenchArtifact;

/// Runs `microscope bench` (or `bench show`) and returns the exit code plus
/// the path to the saved JSON report (when `--web` or a local store needs it).
#[must_use]
pub fn run_bench_with_path(
    args: &BenchArgs,
    color: Option<ColorChoice>,
) -> (ExitCode, Option<(PathBuf, crate::web::WebOptArgs)>) {
    if let Some(BenchCommand::Show(show_args)) = &args.subcommand {
        let (code, path) = show::run_show_with_path(show_args, color);
        return (code, path.map(|p| (p, show_args.web.clone())));
    }

    if let Err(usage_msg) = args.resolve_targets() {
        eprintln!("error: {usage_msg}");
        return (ExitCode::from(2), None);
    }

    let artifact_res = if args.params.is_empty() {
        runner::execute_bench_with_color(args, color).map(|r| BenchArtifact::Single(Box::new(r)))
    } else {
        sweep::execute_sweep(args, color).map(BenchArtifact::Sweep)
    };

    match artifact_res {
        Ok(mut artifact) => {
            let render_opts = args.render_options();
            if let Err(error) = show::emit_artifact(
                &mut artifact,
                args.output.as_deref(),
                args.export_markdown.as_deref(),
                args.json,
                false,
                color,
                render_opts,
            ) {
                return (super::failed(&error), None);
            }

            let mut report_path = args.output.clone().or_else(|| match &artifact {
                BenchArtifact::Single(r) => r.environment.report_path.as_ref().map(PathBuf::from),
                BenchArtifact::Sweep(s) => s.report_path.as_ref().map(PathBuf::from),
            });
            if args.web.web && report_path.is_none() {
                report_path = show::write_temp_web_artifact(&artifact);
            }

            (
                ExitCode::from(artifact.overall_verdict().exit_code()),
                report_path.map(|p| (p, args.web.clone())),
            )
        }
        Err(error) => (super::failed(&error), None),
    }
}

#[cfg(test)]
#[must_use]
pub fn run_bench(args: &BenchArgs, color: Option<ColorChoice>) -> ExitCode {
    run_bench_with_path(args, color).0
}
