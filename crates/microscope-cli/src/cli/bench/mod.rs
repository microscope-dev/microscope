//! Paired benchmark workflow (`microscope bench`).

mod args;
pub mod export;
mod followup;
mod hooks;
pub mod inspect;
mod progress;
pub mod report;
mod runner;
pub mod show;
pub mod stats;
pub mod store;
pub mod sweep;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_integration;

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
            if args.json || args.output.is_some() {
                inspect::enrich_artifact(&mut artifact, render_opts);
            }
            if let Some(path) = &args.output {
                let res = serde_json::to_string_pretty(&artifact)
                    .map_err(anyhow::Error::from)
                    .and_then(|json| {
                        std::fs::write(path, format!("{json}\n")).map_err(anyhow::Error::from)
                    });
                if let Err(error) = res {
                    return (super::failed(&error), None);
                }
            }
            if let Some(md_path) = &args.export_markdown {
                let mut md = Vec::new();
                let res = show::write_artifact_markdown(&artifact, &mut md)
                    .and_then(|()| std::fs::write(md_path, md).map_err(anyhow::Error::from));
                if let Err(error) = res {
                    return (super::failed(&error), None);
                }
            }

            let write_res = if args.json {
                serde_json::to_string_pretty(&artifact)
                    .map_err(anyhow::Error::from)
                    .and_then(|json| super::print(&json).map_err(anyhow::Error::from))
            } else {
                let renderers = super::Renderers::detect(color.unwrap_or_default(), false);
                let mut out = std::io::stdout().lock();
                show::write_artifact_text_with(
                    &artifact,
                    &renderers.stdout(),
                    render_opts,
                    &mut out,
                )
            };
            if let Err(error) = write_res {
                return (super::failed(&error), None);
            }

            let mut report_path = args.output.clone().or_else(|| match &artifact {
                BenchArtifact::Single(r) => r.environment.report_path.as_ref().map(PathBuf::from),
                BenchArtifact::Sweep(s) => s.report_path.as_ref().map(PathBuf::from),
            });
            if args.web.web && report_path.is_none() {
                let tmp = std::env::temp_dir().join(format!(
                    "microscope-bench-web-{}-{}.json",
                    std::process::id(),
                    runner::next_temp_seq()
                ));
                if let Ok(json) = serde_json::to_string_pretty(&artifact)
                    && std::fs::write(&tmp, format!("{json}\n")).is_ok()
                {
                    report_path = Some(tmp);
                }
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
