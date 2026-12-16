#![cfg_attr(not(test), deny(clippy::print_stderr, clippy::print_stdout))]
#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

use std::process::ExitCode;

pub mod client;
pub(crate) mod cloud;
pub(crate) mod config;
pub(crate) mod control;
pub(crate) mod host;
pub(crate) mod inventory;
pub(crate) mod machine;
pub(crate) mod network;
pub(crate) mod poster;
pub(crate) mod recorder;
pub(crate) mod run;
#[cfg(test)]
mod scratch;
pub(crate) mod select;
pub(crate) mod spool;
pub(crate) mod store;
pub(crate) mod symbols;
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
