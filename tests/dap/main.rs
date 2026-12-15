#[allow(dead_code, reason = "harness helpers for DAP tests")]
#[path = "../support/dap.rs"]
mod dap;
#[path = "../support/mod.rs"]
mod support;

mod breakpoints;
mod catchpoints;
mod chaos;
mod console;
mod differential;
mod execution;
mod faults;
mod forks;
mod goroutines;
mod lifecycle;
mod memory;
mod node;
mod output;
mod panics;
mod phases;
mod python;
mod robustness;
mod server;
mod sources;
mod terminal;
mod tokio;
mod variables;
mod watch;
mod writes;
