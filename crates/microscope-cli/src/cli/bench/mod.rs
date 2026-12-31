//! Paired benchmark workflow (`microscope bench`).

mod args;
pub mod export;
mod followup;
mod hooks;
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

use std::process::ExitCode;

use crate::present::terminal::ColorChoice;

pub use args::{BenchArgs, BenchCommand};

use report::BenchArtifact;

#[must_use]
pub fn run_bench(args: &BenchArgs, color: Option<ColorChoice>) -> ExitCode {
    if let Some(BenchCommand::Show(show_args)) = &args.subcommand {
        return show::run_show(show_args, color);
    }

    if let Err(usage_msg) = args.resolve_targets() {
        eprintln!("error: {usage_msg}");
        return ExitCode::from(2);
    }

    let artifact_res = if args.params.is_empty() {
        runner::execute_bench(args).map(|r| BenchArtifact::Single(Box::new(r)))
    } else {
        sweep::execute_sweep(args).map(BenchArtifact::Sweep)
    };

    match artifact_res {
        Ok(artifact) => {
            if let Some(path) = &args.output {
                let res = serde_json::to_string_pretty(&artifact)
                    .map_err(anyhow::Error::from)
                    .and_then(|json| {
                        std::fs::write(path, format!("{json}\n")).map_err(anyhow::Error::from)
                    });
                if let Err(error) = res {
                    return super::failed(&error);
                }
            }
            if let Some(md_path) = &args.export_markdown {
                let mut md = Vec::new();
                let res = show::write_artifact_markdown(&artifact, &mut md)
                    .and_then(|()| std::fs::write(md_path, md).map_err(anyhow::Error::from));
                if let Err(error) = res {
                    return super::failed(&error);
                }
            }

            let write_res = if args.json {
                serde_json::to_string_pretty(&artifact)
                    .map_err(anyhow::Error::from)
                    .and_then(|json| super::print(&json).map_err(anyhow::Error::from))
            } else {
                let renderers = super::Renderers::detect(color.unwrap_or_default(), false);
                let mut out = std::io::stdout().lock();
                show::write_artifact_text(&artifact, &renderers.stdout(), &mut out)
            };
            if let Err(error) = write_res {
                return super::failed(&error);
            }
            ExitCode::from(artifact.overall_verdict().exit_code())
        }
        Err(error) => super::failed(&error),
    }
}
