//! Paired benchmark workflow (`microscope bench`).

mod args;
pub mod export;
mod followup;
mod hooks;
mod progress;
pub mod report;
mod runner;
pub mod stats;
pub mod store;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_integration;

use std::process::ExitCode;

use crate::present::terminal::ColorChoice;

pub use args::BenchArgs;

#[must_use]
pub fn run_bench(args: &BenchArgs, color: Option<ColorChoice>) -> ExitCode {
    if let Err(usage_msg) = args.resolve_targets() {
        eprintln!("error: {usage_msg}");
        return ExitCode::from(2);
    }

    match runner::execute_bench(args) {
        Ok(report) => {
            if let Some(path) = &args.output {
                let res = serde_json::to_string_pretty(&report)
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
                let res = export::write_markdown(&report, &mut md)
                    .and_then(|()| std::fs::write(md_path, md).map_err(anyhow::Error::from));
                if let Err(error) = res {
                    return super::failed(&error);
                }
            }

            let write_res = if args.json {
                serde_json::to_string_pretty(&report)
                    .map_err(anyhow::Error::from)
                    .and_then(|json| super::print(&json).map_err(anyhow::Error::from))
            } else {
                let renderers = super::Renderers::detect(color.unwrap_or_default(), false);
                let mut out = std::io::stdout().lock();
                export::write_text_styled(&report, &renderers.stdout(), &mut out)
            };
            if let Err(error) = write_res {
                return super::failed(&error);
            }
            ExitCode::from(report.overall_verdict.exit_code())
        }
        Err(error) => super::failed(&error),
    }
}
