//! Telemetry collector configuration, TOML overrides, and memory-budget validation.

use std::{net::SocketAddr, path::PathBuf};

use serde::Deserialize;

use crate::{prometheus::ScrapeTarget, sys};

/// Minimum profiler memory reserve (MiB) when profiling is enabled.
pub const DEFAULT_PROFILER_RESERVE_MIB: u32 = 32;
pub const DEFAULT_OTLP_BUDGET_MIB: u32 = 32;
pub const DEFAULT_LOGS_BUDGET_MIB: u32 = 24;
pub const DEFAULT_JOURNALD_BUDGET_MIB: u32 = 16;
pub const DEFAULT_PROMETHEUS_BUDGET_MIB: u32 = 16;
pub const DEFAULT_STATSD_BUDGET_MIB: u32 = 8;
pub const DEFAULT_NORMALIZER_BUDGET_MIB: u32 = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceiverEndpointConfig {
    pub enabled: bool,
    pub bind: SocketAddr,
    pub budget_mib: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatsdConfig {
    pub enabled: bool,
    pub bind: SocketAddr,
    pub unix_socket: Option<PathBuf>,
    pub flush_secs: u64,
    pub budget_mib: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrometheusConfig {
    pub scrape_enabled: bool,
    pub remote_write_enabled: bool,
    pub interval_secs: u64,
    pub targets: Vec<ScrapeTarget>,
    pub budget_mib: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogSourceConfig {
    pub enabled: bool,
    pub pod_logs: bool,
    pub globs: Vec<String>,
    pub multiline_regex: Option<String>,
    pub budget_mib: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournaldConfig {
    pub enabled: bool,
    pub paths: Vec<PathBuf>,
    pub budget_mib: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KmsgConfig {
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostMetricsConfig {
    pub enabled: bool,
    pub interval_secs: u64,
    pub lifecycle_bpf: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct K8sConfig {
    pub enabled: bool,
}

/// Complete telemetry collector configuration (parsed from `agent.toml` or constructed by `microscope run`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TelemetryConfig {
    pub otlp_grpc: ReceiverEndpointConfig,
    pub otlp_http: ReceiverEndpointConfig,
    pub prometheus: PrometheusConfig,
    pub statsd: StatsdConfig,
    pub logs: LogSourceConfig,
    pub journald: JournaldConfig,
    pub kmsg: KmsgConfig,
    pub host_metrics: HostMetricsConfig,
    pub k8s: K8sConfig,
    pub normalizer_budget_mib: u32,
    pub chunk_ms: u64,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            otlp_grpc: ReceiverEndpointConfig {
                enabled: true,
                bind: SocketAddr::from(([127, 0, 0, 1], 4317)),
                budget_mib: DEFAULT_OTLP_BUDGET_MIB / 2,
            },
            otlp_http: ReceiverEndpointConfig {
                enabled: true,
                bind: SocketAddr::from(([127, 0, 0, 1], 4318)),
                budget_mib: DEFAULT_OTLP_BUDGET_MIB / 2,
            },
            prometheus: PrometheusConfig {
                scrape_enabled: true,
                remote_write_enabled: true,
                interval_secs: 15,
                targets: Vec::new(),
                budget_mib: DEFAULT_PROMETHEUS_BUDGET_MIB,
            },
            statsd: StatsdConfig {
                enabled: true,
                bind: SocketAddr::from(([127, 0, 0, 1], 8125)),
                unix_socket: Some(PathBuf::from("/run/microscope/dogstatsd.sock")),
                flush_secs: 10,
                budget_mib: DEFAULT_STATSD_BUDGET_MIB,
            },
            logs: LogSourceConfig {
                enabled: true,
                pod_logs: true,
                globs: Vec::new(),
                multiline_regex: None,
                budget_mib: DEFAULT_LOGS_BUDGET_MIB,
            },
            journald: JournaldConfig {
                enabled: sys::SUPPORTS_LINUX_KERNEL_TELEMETRY,
                paths: vec![
                    PathBuf::from("/var/log/journal"),
                    PathBuf::from("/run/log/journal"),
                ],
                budget_mib: DEFAULT_JOURNALD_BUDGET_MIB,
            },
            kmsg: KmsgConfig {
                enabled: sys::SUPPORTS_LINUX_KERNEL_TELEMETRY,
            },
            host_metrics: HostMetricsConfig {
                enabled: true,
                interval_secs: 15,
                lifecycle_bpf: sys::SUPPORTS_LINUX_KERNEL_TELEMETRY,
            },
            k8s: K8sConfig { enabled: true },
            normalizer_budget_mib: DEFAULT_NORMALIZER_BUDGET_MIB,
            chunk_ms: 5_000,
        }
    }
}

impl TelemetryConfig {
    /// Returns a configuration with every collector disabled (used by `--cluster`
    /// agent or minimal unit tests).
    #[must_use]
    pub fn disabled() -> Self {
        let mut cfg = Self::default();
        cfg.otlp_grpc.enabled = false;
        cfg.otlp_http.enabled = false;
        cfg.prometheus.scrape_enabled = false;
        cfg.prometheus.remote_write_enabled = false;
        cfg.statsd.enabled = false;
        cfg.statsd.unix_socket = None;
        cfg.logs.enabled = false;
        cfg.journald.enabled = false;
        cfg.kmsg.enabled = false;
        cfg.host_metrics.enabled = false;
        cfg.k8s.enabled = false;
        cfg.normalizer_budget_mib = 8;
        cfg
    }

    /// Computes the itemized memory budget across enabled telemetry components.
    #[must_use]
    pub fn budget_items(&self) -> Vec<(&'static str, u32)> {
        let mut items = Vec::new();
        if self.otlp_grpc.enabled {
            items.push(("otlp_grpc", self.otlp_grpc.budget_mib));
        }
        if self.otlp_http.enabled {
            items.push(("otlp_http", self.otlp_http.budget_mib));
        }
        if self.prometheus.scrape_enabled || self.prometheus.remote_write_enabled {
            items.push(("prometheus", self.prometheus.budget_mib));
        }
        if self.statsd.enabled {
            items.push(("statsd", self.statsd.budget_mib));
        }
        if self.logs.enabled {
            items.push(("logs", self.logs.budget_mib));
        }
        if self.journald.enabled {
            items.push(("journald", self.journald.budget_mib));
        }
        items.push(("normalizer", self.normalizer_budget_mib));
        items
    }

    #[must_use]
    pub fn total_telemetry_mib(&self) -> u32 {
        self.budget_items()
            .into_iter()
            .fold(0_u32, |acc, (_, mib)| acc.saturating_add(mib))
    }

    #[must_use]
    pub fn channel_capacity(&self) -> usize {
        // Scale bounded event queue proportionally to normalizer/receiver budget (~1 KiB/event).
        let mib = usize::try_from(self.normalizer_budget_mib.max(4)).unwrap_or(4);
        (mib * 1024).clamp(4_096, 65_536)
    }

    /// Applies overrides from a parsed `[telemetry]` TOML table.
    pub fn apply_toml(&mut self, t: TelemetryToml) -> Result<(), String> {
        if let Some(ep) = t.otlp_grpc {
            apply_endpoint(&mut self.otlp_grpc, ep, "telemetry.otlp_grpc.bind")?;
        }
        if let Some(ep) = t.otlp_http {
            apply_endpoint(&mut self.otlp_http, ep, "telemetry.otlp_http.bind")?;
        }
        if let Some(p) = t.prometheus {
            apply_prometheus(&mut self.prometheus, p);
        }
        if let Some(s) = t.statsd {
            apply_statsd(&mut self.statsd, s)?;
        }
        if let Some(l) = t.logs {
            apply_logs(&mut self.logs, l);
        }
        if let Some(j) = t.journald {
            apply_journald(&mut self.journald, j);
        }
        if let Some(k) = t.kmsg
            && let Some(en) = k.enabled
        {
            self.kmsg.enabled = en;
        }
        if let Some(h) = t.host_metrics {
            apply_host_metrics(&mut self.host_metrics, &h);
        }
        if let Some(k) = t.k8s
            && let Some(en) = k.enabled
        {
            self.k8s.enabled = en;
        }
        if let Some(m) = t.normalizer_budget_mib {
            self.normalizer_budget_mib = m.max(4);
        }
        Ok(())
    }
}

fn apply_endpoint(
    cfg: &mut ReceiverEndpointConfig,
    ep: EndpointToml,
    bind_field: &str,
) -> Result<(), String> {
    if let Some(en) = ep.enabled {
        cfg.enabled = en;
    }
    if let Some(b) = ep.bind {
        cfg.bind = b.parse().map_err(|e| format!("{bind_field} {b:?}: {e}"))?;
    }
    if let Some(m) = ep.budget_mib {
        cfg.budget_mib = m;
    }
    Ok(())
}

fn apply_prometheus(cfg: &mut PrometheusConfig, p: PrometheusToml) {
    if let Some(en) = p.scrape_enabled {
        cfg.scrape_enabled = en;
    }
    if let Some(rw) = p.remote_write_enabled {
        cfg.remote_write_enabled = rw;
    }
    if let Some(iv) = p.interval_secs {
        cfg.interval_secs = iv.max(1);
    }
    if let Some(m) = p.budget_mib {
        cfg.budget_mib = m;
    }
    for tgt in p.targets {
        cfg.targets.push(ScrapeTarget {
            url: tgt.url,
            job: tgt.job,
            project: tgt.project,
            service: tgt.service,
            namespace: String::new(),
            pod: String::new(),
            container: String::new(),
        });
    }
}

fn apply_statsd(cfg: &mut StatsdConfig, s: StatsdToml) -> Result<(), String> {
    if let Some(en) = s.enabled {
        cfg.enabled = en;
    }
    if let Some(b) = s.bind {
        cfg.bind = b
            .parse()
            .map_err(|e| format!("telemetry.statsd.bind {b:?}: {e}"))?;
    }
    if let Some(sock) = s.unix_socket {
        cfg.unix_socket = if sock.as_os_str().is_empty() {
            None
        } else {
            Some(sock)
        };
    }
    if let Some(fs) = s.flush_secs {
        cfg.flush_secs = fs.max(1);
    }
    if let Some(m) = s.budget_mib {
        cfg.budget_mib = m;
    }
    Ok(())
}

fn apply_logs(cfg: &mut LogSourceConfig, l: LogsToml) {
    if let Some(en) = l.enabled {
        cfg.enabled = en;
    }
    if let Some(pl) = l.pod_logs {
        cfg.pod_logs = pl;
    }
    if !l.globs.is_empty() {
        cfg.globs = l.globs;
    }
    if l.multiline_regex.is_some() {
        cfg.multiline_regex = l.multiline_regex;
    }
    if let Some(m) = l.budget_mib {
        cfg.budget_mib = m;
    }
}

fn apply_journald(cfg: &mut JournaldConfig, j: JournaldToml) {
    if let Some(en) = j.enabled {
        cfg.enabled = en;
    }
    if let Some(paths) = j.paths {
        cfg.paths = paths;
    }
    if let Some(m) = j.budget_mib {
        cfg.budget_mib = m;
    }
}

fn apply_host_metrics(cfg: &mut HostMetricsConfig, h: &HostMetricsToml) {
    if let Some(en) = h.enabled {
        cfg.enabled = en;
    }
    if let Some(iv) = h.interval_secs {
        cfg.interval_secs = iv.max(1);
    }
    if let Some(bpf) = h.lifecycle_bpf {
        cfg.lifecycle_bpf = bpf;
    }
}

/// Deserializable TOML representation for `[telemetry]` in `agent.toml`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelemetryToml {
    pub otlp_grpc: Option<EndpointToml>,
    pub otlp_http: Option<EndpointToml>,
    pub prometheus: Option<PrometheusToml>,
    pub statsd: Option<StatsdToml>,
    pub logs: Option<LogsToml>,
    pub journald: Option<JournaldToml>,
    pub kmsg: Option<BoolToml>,
    pub host_metrics: Option<HostMetricsToml>,
    pub k8s: Option<BoolToml>,
    pub normalizer_budget_mib: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointToml {
    pub enabled: Option<bool>,
    pub bind: Option<String>,
    pub budget_mib: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrometheusToml {
    pub scrape_enabled: Option<bool>,
    pub remote_write_enabled: Option<bool>,
    pub interval_secs: Option<u64>,
    pub budget_mib: Option<u32>,
    #[serde(default)]
    pub targets: Vec<ScrapeTargetToml>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScrapeTargetToml {
    pub url: String,
    pub job: String,
    pub project: Option<String>,
    pub service: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatsdToml {
    pub enabled: Option<bool>,
    pub bind: Option<String>,
    pub unix_socket: Option<PathBuf>,
    pub flush_secs: Option<u64>,
    pub budget_mib: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogsToml {
    pub enabled: Option<bool>,
    pub pod_logs: Option<bool>,
    #[serde(default)]
    pub globs: Vec<String>,
    pub multiline_regex: Option<String>,
    pub budget_mib: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournaldToml {
    pub enabled: Option<bool>,
    pub paths: Option<Vec<PathBuf>>,
    pub budget_mib: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoolToml {
    pub enabled: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostMetricsToml {
    pub enabled: Option<bool>,
    pub interval_secs: Option<u64>,
    pub lifecycle_bpf: Option<bool>,
}

/// Validates that profiler + enabled telemetry budgets fit inside `limits_memory_mib`.
///
/// Fails fast with an itemized human-readable breakdown so `microscope agent run`
/// can exit with code 2.
pub fn validate_memory_budget(
    profiler_enabled: bool,
    limits_memory_mib: Option<u32>,
    telemetry: &TelemetryConfig,
) -> Result<(), String> {
    let Some(cap) = limits_memory_mib else {
        return Ok(());
    };
    let mut parts: Vec<(&'static str, u32)> = Vec::new();
    if profiler_enabled {
        parts.push(("profiler", DEFAULT_PROFILER_RESERVE_MIB));
    }
    parts.extend(telemetry.budget_items());
    let total: u32 = parts
        .iter()
        .fold(0_u32, |acc, (_, mib)| acc.saturating_add(*mib));
    if total > cap {
        let breakdown = parts
            .iter()
            .map(|(name, mib)| format!("{name}={mib} MiB"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "configured memory budgets total {total} MiB ({breakdown}) which exceeds limits.memory_mib={cap} MiB; raise limits.memory_mib or lower/disable collector budgets"
        ));
    }
    Ok(())
}
