//! Paired benchmark workflow (`microscope bench`).

mod args;
mod followup;
pub mod report;
mod runner;
pub mod stats;
#[cfg(test)]
mod tests;

use std::process::ExitCode;

pub use args::BenchArgs;

#[must_use]
pub fn run_bench(args: &BenchArgs) -> ExitCode {
    match runner::execute_bench(args) {
        Ok(report) => {
            let write_res = if args.json {
                serde_json::to_string_pretty(&report)
                    .map_err(anyhow::Error::from)
                    .and_then(|json| super::print(&json).map_err(anyhow::Error::from))
            } else {
                let mut out = std::io::stdout().lock();
                report::write_text(&report, &mut out)
            };
            if let Err(error) = write_res {
                return super::failed(&error);
            }
            ExitCode::from(report.overall_verdict.exit_code())
        }
        Err(error) => super::failed(&error),
    }
}
