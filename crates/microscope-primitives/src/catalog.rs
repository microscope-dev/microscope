//! Logical table catalog, ordered enums, function allowlist, and the 20 catalog queries.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Logical tables exposed by Microscope SQL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableName {
    Logs,
    Spans,
    Metrics,
    Histograms,
    Series,
    Attributes,
}

impl TableName {
    pub const ALL: &'static [Self] = &[
        Self::Logs,
        Self::Spans,
        Self::Metrics,
        Self::Histograms,
        Self::Series,
        Self::Attributes,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Logs => "logs",
            Self::Spans => "spans",
            Self::Metrics => "metrics",
            Self::Histograms => "histograms",
            Self::Series => "series",
            Self::Attributes => "attributes",
        }
    }

    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "logs" => Some(Self::Logs),
            "spans" => Some(Self::Spans),
            "metrics" => Some(Self::Metrics),
            "histograms" => Some(Self::Histograms),
            "series" => Some(Self::Series),
            "attributes" => Some(Self::Attributes),
            _ => None,
        }
    }
}

impl fmt::Display for TableName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Logical column types in Microscope SQL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColumnType {
    Timestamp,
    Duration,
    Int,
    Float,
    String,
    Bool,
    Severity,
    SpanKind,
    SpanStatus,
    MetricKind,
    SignalKind,
    AttrScope,
    TraceId,
    SpanId,
    Map,
    Distribution,
    StringList,
    Events,
}

impl ColumnType {
    /// Whether a value holds other values. A query can only select these as they are.
    #[must_use]
    pub const fn is_nested(self) -> bool {
        matches!(self, Self::Map | Self::Events)
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Timestamp => "timestamp",
            Self::Duration => "duration",
            Self::Int => "int",
            Self::Float => "float",
            Self::String => "string",
            Self::Bool => "bool",
            Self::Severity => "severity",
            Self::SpanKind => "span_kind",
            Self::SpanStatus => "span_status",
            Self::MetricKind => "metric_kind",
            Self::SignalKind => "signal_kind",
            Self::AttrScope => "attr_scope",
            Self::TraceId => "trace_id",
            Self::SpanId => "span_id",
            Self::Map => "map<string,string>",
            Self::Distribution => "distribution",
            Self::StringList => "array<string>",
            Self::Events => "array<event>",
        }
    }

    #[must_use]
    pub const fn is_numeric(self) -> bool {
        matches!(self, Self::Int | Self::Float)
    }
}

/// Ordered log severity buckets mapped from `OTel` severity numbers `0..=24`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Unspecified,
    Trace,
    Debug,
    Info,
    Warn,
    Error,
    Fatal,
}

impl Severity {
    /// Inclusive `OTel` severity number range `(lo, hi)` for this named level.
    #[must_use]
    pub const fn range(self) -> (u8, u8) {
        match self {
            Self::Unspecified => (0, 0),
            Self::Trace => (1, 4),
            Self::Debug => (5, 8),
            Self::Info => (9, 12),
            Self::Warn => (13, 16),
            Self::Error => (17, 20),
            Self::Fatal => (21, 24),
        }
    }

    #[must_use]
    pub const fn from_number(num: u8) -> Self {
        match num {
            0 => Self::Unspecified,
            1..=4 => Self::Trace,
            5..=8 => Self::Debug,
            9..=12 => Self::Info,
            13..=16 => Self::Warn,
            17..=20 => Self::Error,
            _ => Self::Fatal,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unspecified => "unspecified",
            Self::Trace => "trace",
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
            Self::Fatal => "fatal",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "unspecified" => Some(Self::Unspecified),
            "trace" => Some(Self::Trace),
            "debug" => Some(Self::Debug),
            "info" => Some(Self::Info),
            "warn" | "warning" => Some(Self::Warn),
            "error" | "err" => Some(Self::Error),
            "fatal" | "critical" => Some(Self::Fatal),
            _ => None,
        }
    }

    pub const NAMES: &'static [&'static str] = &[
        "unspecified",
        "trace",
        "debug",
        "info",
        "warn",
        "error",
        "fatal",
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u8)]
#[serde(rename_all = "snake_case")]
pub enum SpanKind {
    Unspecified = 0,
    Internal = 1,
    Server = 2,
    Client = 3,
    Producer = 4,
    Consumer = 5,
}

impl SpanKind {
    #[must_use]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Internal,
            2 => Self::Server,
            3 => Self::Client,
            4 => Self::Producer,
            5 => Self::Consumer,
            _ => Self::Unspecified,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unspecified => "unspecified",
            Self::Internal => "internal",
            Self::Server => "server",
            Self::Client => "client",
            Self::Producer => "producer",
            Self::Consumer => "consumer",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "unspecified" => Some(Self::Unspecified),
            "internal" => Some(Self::Internal),
            "server" => Some(Self::Server),
            "client" => Some(Self::Client),
            "producer" => Some(Self::Producer),
            "consumer" => Some(Self::Consumer),
            _ => None,
        }
    }

    pub const NAMES: &'static [&'static str] = &[
        "unspecified",
        "internal",
        "server",
        "client",
        "producer",
        "consumer",
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u8)]
#[serde(rename_all = "snake_case")]
pub enum SpanStatus {
    Unset = 0,
    Ok = 1,
    Error = 2,
}

impl SpanStatus {
    #[must_use]
    pub const fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Ok,
            2 => Self::Error,
            _ => Self::Unset,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unset => "unset",
            Self::Ok => "ok",
            Self::Error => "error",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "unset" => Some(Self::Unset),
            "ok" => Some(Self::Ok),
            "error" => Some(Self::Error),
            _ => None,
        }
    }

    pub const NAMES: &'static [&'static str] = &["unset", "ok", "error"];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricKind {
    Counter,
    Gauge,
    Histogram,
}

impl MetricKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::Gauge => "gauge",
            Self::Histogram => "histogram",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "counter" => Some(Self::Counter),
            "gauge" => Some(Self::Gauge),
            "histogram" => Some(Self::Histogram),
            _ => None,
        }
    }

    pub const NAMES: &'static [&'static str] = &["counter", "gauge", "histogram"];
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[repr(u8)]
#[serde(rename_all = "snake_case")]
pub enum SignalKind {
    #[default]
    Logs = 1,
    Spans = 2,
    Metrics = 3,
    Histograms = 4,
}

impl SignalKind {
    #[must_use]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Logs),
            2 => Some(Self::Spans),
            3 => Some(Self::Metrics),
            4 => Some(Self::Histograms),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Logs => "logs",
            Self::Spans => "spans",
            Self::Metrics => "metrics",
            Self::Histograms => "histograms",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "logs" => Some(Self::Logs),
            "spans" => Some(Self::Spans),
            "metrics" => Some(Self::Metrics),
            "histograms" => Some(Self::Histograms),
            _ => None,
        }
    }

    pub const NAMES: &'static [&'static str] = &["logs", "spans", "metrics", "histograms"];
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[repr(u8)]
#[serde(rename_all = "snake_case")]
pub enum AttrScope {
    #[default]
    Attrs = 1,
    Resource = 2,
}

impl AttrScope {
    #[must_use]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Attrs),
            2 => Some(Self::Resource),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Attrs => "attrs",
            Self::Resource => "resource",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "attrs" | "labels" => Some(Self::Attrs),
            "resource" => Some(Self::Resource),
            _ => None,
        }
    }

    pub const NAMES: &'static [&'static str] = &["attrs", "resource"];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ColumnSpec {
    pub name: &'static str,
    #[serde(rename = "type", serialize_with = "serialize_type")]
    pub ty: ColumnType,
    pub raw_only: bool,
    pub description: &'static str,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes fields by reference"
)]
fn serialize_type<S: serde::Serializer>(ty: &ColumnType, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(ty.as_str())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct TableSpec {
    pub name: TableName,
    pub summary: &'static str,
    pub has_ts: bool,
    #[serde(skip)]
    pub raw_retention_days: Option<u16>,
    pub columns: &'static [ColumnSpec],
}

impl TableSpec {
    #[must_use]
    pub fn column(&self, name: &str) -> Option<&'static ColumnSpec> {
        self.columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
    }

    #[must_use]
    pub fn column_names(&self) -> Vec<&'static str> {
        self.columns.iter().map(|c| c.name).collect()
    }
}

macro_rules! define_table_columns {
    ($name:ident, pod_raw = $pod_raw:expr, host_raw = $host_raw:expr, [$($extra:expr),* $(,)?]) => {
        const $name: &[ColumnSpec] = &[
            ColumnSpec {
                name: "project",
                ty: ColumnType::String,
                raw_only: false,
                description: "Project name",
            },
            ColumnSpec {
                name: "service",
                ty: ColumnType::String,
                raw_only: false,
                description: "Service name",
            },
            ColumnSpec {
                name: "env",
                ty: ColumnType::String,
                raw_only: false,
                description: "Deployment environment",
            },
            ColumnSpec {
                name: "version",
                ty: ColumnType::String,
                raw_only: false,
                description: "Service version",
            },
            ColumnSpec {
                name: "host",
                ty: ColumnType::String,
                raw_only: $host_raw,
                description: "Agent machine hostname",
            },
            ColumnSpec {
                name: "process",
                ty: ColumnType::String,
                raw_only: false,
                description: "Process executable name",
            },
            ColumnSpec {
                name: "container",
                ty: ColumnType::String,
                raw_only: false,
                description: "Container name",
            },
            ColumnSpec {
                name: "namespace",
                ty: ColumnType::String,
                raw_only: false,
                description: "Kubernetes namespace",
            },
            ColumnSpec {
                name: "pod",
                ty: ColumnType::String,
                raw_only: $pod_raw,
                description: "Kubernetes pod name (resource['k8s.pod.name'])",
            },
            $($extra),*
        ];
    };
}

define_table_columns!(
    LOGS_COLUMNS,
    pod_raw = true,
    host_raw = true,
    [
        ColumnSpec {
            name: "ts",
            ty: ColumnType::Timestamp,
            raw_only: false,
            description: "Log record UTC timestamp",
        },
        ColumnSpec {
            name: "observed_ts",
            ty: ColumnType::Timestamp,
            raw_only: true,
            description: "Time the collector observed the record",
        },
        ColumnSpec {
            name: "severity",
            ty: ColumnType::Severity,
            raw_only: false,
            description: "Ordered severity (trace, debug, info, warn, error, fatal)",
        },
        ColumnSpec {
            name: "body",
            ty: ColumnType::String,
            raw_only: true,
            description: "Log message text",
        },
        ColumnSpec {
            name: "event",
            ty: ColumnType::String,
            raw_only: false,
            description: "Structured event kind (e.g. oom_kill, container_restart, crash)",
        },
        ColumnSpec {
            name: "trace_id",
            ty: ColumnType::TraceId,
            raw_only: true,
            description: "32-char lowercase hex OpenTelemetry trace ID",
        },
        ColumnSpec {
            name: "span_id",
            ty: ColumnType::SpanId,
            raw_only: true,
            description: "16-char lowercase hex OpenTelemetry span ID",
        },
        ColumnSpec {
            name: "pid",
            ty: ColumnType::Int,
            raw_only: true,
            description: "OS process ID",
        },
        ColumnSpec {
            name: "tid",
            ty: ColumnType::Int,
            raw_only: true,
            description: "OS thread ID",
        },
        ColumnSpec {
            name: "attrs",
            ty: ColumnType::Map,
            raw_only: true,
            description: "Record attributes map",
        },
        ColumnSpec {
            name: "resource",
            ty: ColumnType::Map,
            raw_only: true,
            description: "Resource attributes map",
        },
    ]
);

define_table_columns!(
    SPANS_COLUMNS,
    pod_raw = true,
    host_raw = true,
    [
        ColumnSpec {
            name: "ts",
            ty: ColumnType::Timestamp,
            raw_only: false,
            description: "Span start UTC timestamp",
        },
        ColumnSpec {
            name: "duration",
            ty: ColumnType::Duration,
            raw_only: false,
            description: "Span duration",
        },
        ColumnSpec {
            name: "name",
            ty: ColumnType::String,
            raw_only: false,
            description: "Span operation name",
        },
        ColumnSpec {
            name: "kind",
            ty: ColumnType::SpanKind,
            raw_only: false,
            description: "Span kind (unspecified, internal, server, client, producer, consumer)",
        },
        ColumnSpec {
            name: "status",
            ty: ColumnType::SpanStatus,
            raw_only: false,
            description: "Span status (unset, ok, error)",
        },
        ColumnSpec {
            name: "status_message",
            ty: ColumnType::String,
            raw_only: true,
            description: "Error or status message",
        },
        ColumnSpec {
            name: "trace_id",
            ty: ColumnType::TraceId,
            raw_only: true,
            description: "32-char lowercase hex trace ID",
        },
        ColumnSpec {
            name: "span_id",
            ty: ColumnType::SpanId,
            raw_only: true,
            description: "16-char lowercase hex span ID",
        },
        ColumnSpec {
            name: "parent_id",
            ty: ColumnType::SpanId,
            raw_only: true,
            description: "16-char lowercase hex parent span ID",
        },
        ColumnSpec {
            name: "pid",
            ty: ColumnType::Int,
            raw_only: true,
            description: "OS process ID",
        },
        ColumnSpec {
            name: "tid",
            ty: ColumnType::Int,
            raw_only: true,
            description: "OS thread ID",
        },
        ColumnSpec {
            name: "attrs",
            ty: ColumnType::Map,
            raw_only: true,
            description: "Span attributes map",
        },
        ColumnSpec {
            name: "events",
            ty: ColumnType::Events,
            raw_only: true,
            description: "Events recorded during the span, each with ts, name and attrs",
        },
        ColumnSpec {
            name: "resource",
            ty: ColumnType::Map,
            raw_only: true,
            description: "Resource attributes map",
        },
    ]
);

define_table_columns!(
    METRICS_COLUMNS,
    pod_raw = false,
    host_raw = false,
    [
        ColumnSpec {
            name: "ts",
            ty: ColumnType::Timestamp,
            raw_only: false,
            description: "Sample UTC timestamp",
        },
        ColumnSpec {
            name: "name",
            ty: ColumnType::String,
            raw_only: false,
            description: "Metric name",
        },
        ColumnSpec {
            name: "kind",
            ty: ColumnType::MetricKind,
            raw_only: false,
            description: "Metric kind (counter or gauge)",
        },
        ColumnSpec {
            name: "unit",
            ty: ColumnType::String,
            raw_only: false,
            description: "Metric unit",
        },
        ColumnSpec {
            name: "value",
            ty: ColumnType::Float,
            raw_only: false,
            description: "Observed sample value",
        },
        ColumnSpec {
            name: "labels",
            ty: ColumnType::Map,
            raw_only: false,
            description: "Series attributes/labels map",
        },
    ]
);

define_table_columns!(
    HISTOGRAMS_COLUMNS,
    pod_raw = false,
    host_raw = false,
    [
        ColumnSpec {
            name: "ts",
            ty: ColumnType::Timestamp,
            raw_only: false,
            description: "Histogram sample UTC timestamp",
        },
        ColumnSpec {
            name: "name",
            ty: ColumnType::String,
            raw_only: false,
            description: "Histogram metric name",
        },
        ColumnSpec {
            name: "unit",
            ty: ColumnType::String,
            raw_only: false,
            description: "Histogram unit",
        },
        ColumnSpec {
            name: "count",
            ty: ColumnType::Int,
            raw_only: false,
            description: "Sample count increase in interval",
        },
        ColumnSpec {
            name: "sum",
            ty: ColumnType::Float,
            raw_only: false,
            description: "Sample sum increase in interval",
        },
        ColumnSpec {
            name: "value",
            ty: ColumnType::Distribution,
            raw_only: false,
            description: "Histogram distribution (valid only inside quantile(q, value))",
        },
        ColumnSpec {
            name: "labels",
            ty: ColumnType::Map,
            raw_only: false,
            description: "Series attributes/labels map",
        },
    ]
);

define_table_columns!(
    SERIES_COLUMNS,
    pod_raw = false,
    host_raw = false,
    [
        ColumnSpec {
            name: "name",
            ty: ColumnType::String,
            raw_only: false,
            description: "Metric name",
        },
        ColumnSpec {
            name: "kind",
            ty: ColumnType::MetricKind,
            raw_only: false,
            description: "Metric kind (counter, gauge, histogram)",
        },
        ColumnSpec {
            name: "unit",
            ty: ColumnType::String,
            raw_only: false,
            description: "Metric unit",
        },
        ColumnSpec {
            name: "labels",
            ty: ColumnType::Map,
            raw_only: false,
            description: "Series attributes/labels map",
        },
        ColumnSpec {
            name: "first_seen",
            ty: ColumnType::Timestamp,
            raw_only: false,
            description: "Earliest UTC timestamp seen for this series",
        },
        ColumnSpec {
            name: "last_seen",
            ty: ColumnType::Timestamp,
            raw_only: false,
            description: "Latest UTC timestamp seen for this series",
        },
    ]
);

const ATTRIBUTES_COLUMNS: &[ColumnSpec] = &[
    ColumnSpec {
        name: "project",
        ty: ColumnType::String,
        raw_only: false,
        description: "Project name",
    },
    ColumnSpec {
        name: "service",
        ty: ColumnType::String,
        raw_only: false,
        description: "Service name",
    },
    ColumnSpec {
        name: "signal",
        ty: ColumnType::SignalKind,
        raw_only: false,
        description: "Signal (logs, spans, metrics, histograms)",
    },
    ColumnSpec {
        name: "scope",
        ty: ColumnType::AttrScope,
        raw_only: false,
        description: "Attribute scope (attrs or resource)",
    },
    ColumnSpec {
        name: "key",
        ty: ColumnType::String,
        raw_only: false,
        description: "Attribute or label key",
    },
    ColumnSpec {
        name: "count",
        ty: ColumnType::Int,
        raw_only: false,
        description: "Observed occurrences",
    },
    ColumnSpec {
        name: "examples",
        ty: ColumnType::StringList,
        raw_only: false,
        description: "Up to 5 example values",
    },
];

pub const TABLES: &[TableSpec] = &[
    TableSpec {
        name: TableName::Logs,
        summary: "Log lines and structured machine/cluster events",
        has_ts: true,
        raw_retention_days: Some(7),
        columns: LOGS_COLUMNS,
    },
    TableSpec {
        name: TableName::Spans,
        summary: "Distributed trace spans",
        has_ts: true,
        raw_retention_days: Some(7),
        columns: SPANS_COLUMNS,
    },
    TableSpec {
        name: TableName::Metrics,
        summary: "Counter and gauge metric points",
        has_ts: true,
        raw_retention_days: Some(60),
        columns: METRICS_COLUMNS,
    },
    TableSpec {
        name: TableName::Histograms,
        summary: "Explicit and exponential histogram points",
        has_ts: true,
        raw_retention_days: Some(60),
        columns: HISTOGRAMS_COLUMNS,
    },
    TableSpec {
        name: TableName::Series,
        summary: "Distinct metric series metadata",
        has_ts: false,
        raw_retention_days: None,
        columns: SERIES_COLUMNS,
    },
    TableSpec {
        name: TableName::Attributes,
        summary: "Discovered attribute and label keys with examples",
        has_ts: false,
        raw_retention_days: None,
        columns: ATTRIBUTES_COLUMNS,
    },
];

#[must_use]
pub const fn table_spec(name: TableName) -> &'static TableSpec {
    match name {
        TableName::Logs => &TABLES[0],
        TableName::Spans => &TABLES[1],
        TableName::Metrics => &TABLES[2],
        TableName::Histograms => &TABLES[3],
        TableName::Series => &TABLES[4],
        TableName::Attributes => &TABLES[5],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct FunctionSpec {
    pub name: &'static str,
    pub is_aggregate: bool,
    #[serde(skip)]
    pub min_args: usize,
    #[serde(skip)]
    pub max_args: usize,
    pub signature: &'static str,
    pub description: &'static str,
}

pub const FUNCTIONS: &[FunctionSpec] = &[
    // Aggregates
    FunctionSpec {
        name: "count",
        is_aggregate: true,
        min_args: 0,
        max_args: 1,
        signature: "count(*) | count(x) | count(DISTINCT x)",
        description: "Count rows or non-null values",
    },
    FunctionSpec {
        name: "sum",
        is_aggregate: true,
        min_args: 1,
        max_args: 1,
        signature: "sum(x)",
        description: "Sum numeric or duration values",
    },
    FunctionSpec {
        name: "avg",
        is_aggregate: true,
        min_args: 1,
        max_args: 1,
        signature: "avg(x)",
        description: "Arithmetic mean of numeric or duration values",
    },
    FunctionSpec {
        name: "min",
        is_aggregate: true,
        min_args: 1,
        max_args: 1,
        signature: "min(x)",
        description: "Minimum value",
    },
    FunctionSpec {
        name: "max",
        is_aggregate: true,
        min_args: 1,
        max_args: 1,
        signature: "max(x)",
        description: "Maximum value",
    },
    FunctionSpec {
        name: "quantile",
        is_aggregate: true,
        min_args: 2,
        max_args: 2,
        signature: "quantile(q, expr)",
        description: "Quantile q in (0, 1) over span durations, numeric values, or histogram distributions",
    },
    FunctionSpec {
        name: "rate",
        is_aggregate: true,
        min_args: 1,
        max_args: 1,
        signature: "rate(value)",
        description: "Per-second increase rate of a counter metric",
    },
    FunctionSpec {
        name: "increase",
        is_aggregate: true,
        min_args: 1,
        max_args: 1,
        signature: "increase(value)",
        description: "Total increase of a counter metric over the window/bucket",
    },
    FunctionSpec {
        name: "last",
        is_aggregate: true,
        min_args: 1,
        max_args: 1,
        signature: "last(value)",
        description: "Value at the latest timestamp in the group",
    },
    // Time & search
    FunctionSpec {
        name: "now",
        is_aggregate: false,
        min_args: 0,
        max_args: 0,
        signature: "now()",
        description: "Current UTC query timestamp",
    },
    FunctionSpec {
        name: "time_bucket",
        is_aggregate: false,
        min_args: 2,
        max_args: 2,
        signature: "time_bucket(ts, 'interval')",
        description: "Floor timestamp to epoch-aligned interval bucket",
    },
    FunctionSpec {
        name: "search",
        is_aggregate: false,
        min_args: 2,
        max_args: 2,
        signature: "search(body, 'words')",
        description: "Case-insensitive token search matching all words",
    },
    // Scalar string/math/null
    FunctionSpec {
        name: "lower",
        is_aggregate: false,
        min_args: 1,
        max_args: 1,
        signature: "lower(s)",
        description: "Lowercase string",
    },
    FunctionSpec {
        name: "upper",
        is_aggregate: false,
        min_args: 1,
        max_args: 1,
        signature: "upper(s)",
        description: "Uppercase string",
    },
    FunctionSpec {
        name: "length",
        is_aggregate: false,
        min_args: 1,
        max_args: 1,
        signature: "length(s)",
        description: "Character length of string",
    },
    FunctionSpec {
        name: "substr",
        is_aggregate: false,
        min_args: 2,
        max_args: 3,
        signature: "substr(s, start[, len])",
        description: "1-based substring",
    },
    FunctionSpec {
        name: "split_part",
        is_aggregate: false,
        min_args: 3,
        max_args: 3,
        signature: "split_part(s, delim, index)",
        description: "1-based split segment",
    },
    FunctionSpec {
        name: "abs",
        is_aggregate: false,
        min_args: 1,
        max_args: 1,
        signature: "abs(x)",
        description: "Absolute value",
    },
    FunctionSpec {
        name: "round",
        is_aggregate: false,
        min_args: 1,
        max_args: 2,
        signature: "round(x[, digits])",
        description: "Round floating-point number",
    },
    FunctionSpec {
        name: "floor",
        is_aggregate: false,
        min_args: 1,
        max_args: 1,
        signature: "floor(x)",
        description: "Round down to integer value",
    },
    FunctionSpec {
        name: "ceil",
        is_aggregate: false,
        min_args: 1,
        max_args: 1,
        signature: "ceil(x)",
        description: "Round up to integer value",
    },
    FunctionSpec {
        name: "coalesce",
        is_aggregate: false,
        min_args: 2,
        max_args: 16,
        signature: "coalesce(a, b, ...)",
        description: "First non-null argument",
    },
    FunctionSpec {
        name: "nullif",
        is_aggregate: false,
        min_args: 2,
        max_args: 2,
        signature: "nullif(a, b)",
        description: "NULL if a = b, else a",
    },
];

#[must_use]
pub fn function_spec(name: &str) -> Option<&'static FunctionSpec> {
    FUNCTIONS.iter().find(|f| f.name.eq_ignore_ascii_case(name))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct CatalogQuery {
    pub id: u8,
    #[serde(skip)]
    pub category: &'static str,
    pub title: &'static str,
    pub sql: &'static str,
}

/// `schemas/schema-output.schema.json`. Only a connected source can supply live attributes.
#[derive(Debug, Serialize)]
pub struct SchemaOutput<T> {
    pub schema_version: u32,
    pub tables: Vec<&'static TableSpec>,
    pub functions: &'static [FunctionSpec],
    pub examples: Vec<&'static CatalogQuery>,
    pub live_attributes: Vec<T>,
}

#[must_use]
pub fn schema_output<T>(table: Option<TableName>, live_attributes: Vec<T>) -> SchemaOutput<T> {
    SchemaOutput {
        schema_version: 1,
        tables: TABLES
            .iter()
            .filter(|t| table.is_none_or(|name| t.name == name))
            .collect(),
        functions: FUNCTIONS,
        examples: CATALOG_QUERIES
            .iter()
            .filter(|q| table.is_none_or(|name| q.sql.to_ascii_lowercase().contains(name.as_str())))
            .collect(),
        live_attributes,
    }
}

/// The twenty canonical catalog queries covering logs, traces, metrics, and discovery.
pub const CATALOG_QUERIES: &[CatalogQuery] = &[
    CatalogQuery {
        id: 1,
        category: "logs",
        title: "What errors did checkout log in the last 15 minutes?",
        sql: "SELECT ts, host, body FROM logs WHERE service = 'checkout' AND severity >= 'error' AND ts > now() - INTERVAL '15 minutes' ORDER BY ts DESC LIMIT 50",
    },
    CatalogQuery {
        id: 2,
        category: "logs",
        title: "Which services logged the most warnings and errors this hour?",
        sql: "SELECT service, count(*) AS lines FROM logs WHERE severity >= 'warn' GROUP BY service ORDER BY lines DESC LIMIT 10",
    },
    CatalogQuery {
        id: 3,
        category: "logs",
        title: "Where did \"connection refused\" show up today?",
        sql: "SELECT service, host, count(*) AS hits, max(ts) AS last_seen FROM logs WHERE search(body, 'connection refused') AND ts > now() - INTERVAL '1 day' GROUP BY service, host ORDER BY hits DESC",
    },
    CatalogQuery {
        id: 4,
        category: "logs",
        title: "Did errors go up after the deploy?",
        sql: "SELECT time_bucket(ts, '5 minutes') AS t, version, count(*) AS errors FROM logs WHERE service = 'checkout' AND severity >= 'error' AND ts > now() - INTERVAL '6 hours' GROUP BY t, version ORDER BY t",
    },
    CatalogQuery {
        id: 5,
        category: "logs",
        title: "Everything one user hit",
        sql: "SELECT ts, service, body FROM logs WHERE attrs['user.id'] = '8812' ORDER BY ts",
    },
    CatalogQuery {
        id: 6,
        category: "logs",
        title: "Which pods were OOM-killed, and how often?",
        sql: "SELECT namespace, pod, count(*) AS kills, max(ts) AS last FROM logs WHERE event = 'oom_kill' AND ts > now() - INTERVAL '1 day' GROUP BY namespace, pod ORDER BY kills DESC",
    },
    CatalogQuery {
        id: 7,
        category: "logs",
        title: "Which containers keep restarting, and why?",
        sql: "SELECT pod, attrs['reason'] AS reason, count(*) AS restarts FROM logs WHERE event = 'container_restart' AND ts > now() - INTERVAL '1 day' GROUP BY pod, reason ORDER BY restarts DESC",
    },
    CatalogQuery {
        id: 8,
        category: "traces",
        title: "p50 and p99 per route",
        sql: "SELECT name, count(*) AS requests, quantile(0.5, duration) AS p50, quantile(0.99, duration) AS p99 FROM spans WHERE service = 'checkout' AND kind = 'server' GROUP BY name ORDER BY p99 DESC",
    },
    CatalogQuery {
        id: 9,
        category: "traces",
        title: "The 20 slowest requests over 500 ms",
        sql: "SELECT ts, trace_id, name, duration FROM spans WHERE service = 'checkout' AND kind = 'server' AND duration > INTERVAL '500 ms' ORDER BY duration DESC LIMIT 20",
    },
    CatalogQuery {
        id: 10,
        category: "traces",
        title: "Error rate per operation",
        sql: "SELECT name, count(*) AS calls, 100.0 * count(*) FILTER (WHERE status = 'error') / count(*) AS error_pct FROM spans WHERE service = 'checkout' GROUP BY name HAVING count(*) > 100 ORDER BY error_pct DESC",
    },
    CatalogQuery {
        id: 11,
        category: "traces",
        title: "Which downstream calls are slow?",
        sql: "SELECT attrs['server.address'] AS peer, name, quantile(0.99, duration) AS p99 FROM spans WHERE service = 'checkout' AND kind = 'client' GROUP BY peer, name ORDER BY p99 DESC LIMIT 10",
    },
    CatalogQuery {
        id: 12,
        category: "traces",
        title: "Did the new version get slower?",
        sql: "SELECT version, count(*) AS requests, quantile(0.99, duration) AS p99 FROM spans WHERE service = 'checkout' AND name = 'POST /orders' AND ts > now() - INTERVAL '1 day' GROUP BY version",
    },
    CatalogQuery {
        id: 13,
        category: "traces",
        title: "Every log line of one trace",
        sql: "SELECT ts, service, severity, body FROM logs WHERE trace_id = '4bf92f3577b34da6a3ce929d0e0e4736' ORDER BY ts",
    },
    CatalogQuery {
        id: 14,
        category: "metrics",
        title: "Requests per second by status code",
        sql: "SELECT time_bucket(ts, '1 minute') AS t, labels['code'] AS code, rate(value) AS per_sec FROM metrics WHERE name = 'http_requests_total' AND service = 'api' GROUP BY t, code ORDER BY t",
    },
    CatalogQuery {
        id: 15,
        category: "metrics",
        title: "Memory against its limit, per pod (two metrics, no join)",
        sql: "SELECT pod, max(value) FILTER (WHERE name = 'container.memory.usage') / max(value) FILTER (WHERE name = 'container.memory.limit') AS used_of_limit FROM metrics WHERE namespace = 'shop' AND ts > now() - INTERVAL '10 minutes' GROUP BY pod ORDER BY used_of_limit DESC",
    },
    CatalogQuery {
        id: 16,
        category: "metrics",
        title: "Which containers are CPU-throttled?",
        sql: "SELECT pod, rate(value) AS throttled_sec_per_sec FROM metrics WHERE name = 'container.cpu.throttled_time' GROUP BY pod HAVING rate(value) > 0.05 ORDER BY 2 DESC",
    },
    CatalogQuery {
        id: 17,
        category: "metrics",
        title: "p99 from a histogram metric, over a week",
        sql: "SELECT time_bucket(ts, '1 hour') AS t, quantile(0.99, value) AS p99 FROM histograms WHERE name = 'http.server.request.duration' AND service = 'api' AND ts > now() - INTERVAL '7 days' GROUP BY t ORDER BY t",
    },
    CatalogQuery {
        id: 18,
        category: "metrics",
        title: "Current value of a gauge on each host",
        sql: "SELECT host, last(value) AS connections FROM metrics WHERE name = 'pg_stat_activity_count' GROUP BY host",
    },
    CatalogQuery {
        id: 19,
        category: "discovery",
        title: "What metrics does postgres expose?",
        sql: "SELECT name, kind, unit, count(*) AS series FROM series WHERE service = 'postgres' GROUP BY name, kind, unit ORDER BY name",
    },
    CatalogQuery {
        id: 20,
        category: "discovery",
        title: "Which attributes do checkout's spans carry?",
        sql: "SELECT key, count, examples FROM attributes WHERE signal = 'spans' AND service = 'checkout' ORDER BY count DESC",
    },
];

/// ASCII-lowercase tokenization matching `ClickHouse` `splitByNonAlpha` + `lower(body)`.
///
/// Note: `ClickHouse` `splitByNonAlpha` / `hasToken` treats `_` as a separator
/// (word bytes are strictly `[0-9A-Za-z]`).
#[must_use]
pub fn tokenize_search(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, b) in text.bytes().enumerate() {
        let is_word = b.is_ascii_alphanumeric();
        if is_word {
            if start.is_none() {
                start = Some(idx);
            }
        } else if let Some(s) = start.take() {
            tokens.push(text[s..idx].to_ascii_lowercase());
        }
    }
    if let Some(s) = start {
        tokens.push(text[s..].to_ascii_lowercase());
    }
    tokens
}
