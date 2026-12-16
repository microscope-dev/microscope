#![cfg_attr(not(test), deny(clippy::print_stderr, clippy::print_stdout))]

use std::process::ExitCode;

pub mod client;
pub mod cloud;
pub mod config;
pub mod control;
pub mod host;
pub mod inventory;
pub mod machine;
pub mod network;
pub mod poster;
pub mod recorder;
pub mod run;
#[cfg(test)]
mod scratch;
pub mod select;
pub mod spool;
pub mod store;
pub mod symbols;
pub mod telemetry;
pub use microscope_cloud_wire::{AgentArgs, AgentCommand, wire};

#[must_use]
pub fn main(args: &AgentArgs) -> ExitCode {
    let result = match &args.command {
        AgentCommand::Run { config, cluster } => {
            if *cluster {
                run::run_cluster(config.as_deref())
            } else {
                run::run(config.as_deref())
            }
        }
        AgentCommand::Status { config, json } => run::status(config.as_deref(), *json),
    };
    result.unwrap_or_else(|error| {
        write_stderr(format_args!("error: {error:#}"));
        ExitCode::from(2)
    })
}

pub(crate) fn log(message: std::fmt::Arguments<'_>) {
    write_stderr(format_args!("microscope agent: {message}"));
}

fn write_stderr(line: std::fmt::Arguments<'_>) {
    use std::io::Write as _;
    let _ = writeln!(std::io::stderr().lock(), "{line}");
}
