//! Unified telemetry collection pipeline shared between `microscope agent`
//! and `microscope run` (local mode).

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

mod config;
pub mod counters;
mod error;
pub mod host_metrics;
pub mod identity;
pub mod journald;
pub mod kmsg;
mod logs_parse;
pub mod logs_tail;
pub mod normalizer;
pub mod otlp;
pub mod otlp_json;
pub mod peer_identity;
pub mod prometheus;
mod runtime;
#[cfg(test)]
mod runtime_tests;
#[cfg(test)]
mod scratch;
pub mod statsd;
pub mod sys;

pub use config::{
    BoolToml, DEFAULT_JOURNALD_BUDGET_MIB, DEFAULT_LOGS_BUDGET_MIB, DEFAULT_NORMALIZER_BUDGET_MIB,
    DEFAULT_OTLP_BUDGET_MIB, DEFAULT_PROFILER_RESERVE_MIB, DEFAULT_PROMETHEUS_BUDGET_MIB,
    DEFAULT_STATSD_BUDGET_MIB, EndpointToml, HostMetricsConfig, HostMetricsToml, JournaldConfig,
    JournaldToml, K8sConfig, KmsgConfig, LogSourceConfig, LogsToml, PrometheusConfig,
    PrometheusToml, ReceiverEndpointConfig, ScrapeTargetToml, StatsdConfig, StatsdToml,
    TelemetryConfig, TelemetryToml, validate_memory_budget,
};
pub use error::{Error, Result};
pub use runtime::{BoundReceivers, TelemetryRuntime};

pub(crate) use runtime::Source;
