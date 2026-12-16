//! Re-exports `microscope-telemetry` and attaches Kubernetes watchers (`k8s`)
//! for fleet agent mode.

pub use microscope_telemetry::*;

pub mod k8s;

#[cfg(test)]
mod integration_tests;
