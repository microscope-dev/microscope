//! In-memory reference interpreter for Microscope SQL.
//!
//! Acts as the executable specification and third engine in differential testing
//! alongside DuckDB and ClickHouse.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ast::{
    BinaryOp, Expr, ExprKind, GroupItem, Interval, Literal, OrderExpr, Query, SelectItem, TableName,
};
use crate::catalog::{
    AttrScope, ColumnType, MetricKind, Severity, SignalKind, SpanKind, SpanStatus, table_spec,
};

/// Shared 9 identity columns carried on every signal row.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub project: String,
    pub service: String,
    pub env: String,
    pub version: String,
    pub host: String,
    pub process: String,
    pub container: String,
    pub namespace: String,
    pub pod: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRow {
    pub id: Identity,
    pub ts_ns: i64,
    pub observed_ts_ns: i64,
    pub severity: u8,
    pub body: String,
    pub event: String,
    pub trace_id: [u8; 16],
    pub span_id: u64,
    pub pid: i64,
    pub tid: i64,
    pub attrs: BTreeMap<String, String>,
    pub resource: BTreeMap<String, String>,
}

/// Something that happened during a span, such as an exception.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SpanEvent {
    pub ts_ns: i64,
    pub name: String,
    pub attrs: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanRow {
    pub id: Identity,
    pub ts_ns: i64,
    pub duration_ns: i64,
    pub name: String,
    pub kind: u8,
    pub status: u8,
    pub status_message: String,
    pub trace_id: [u8; 16],
    pub span_id: u64,
    pub parent_id: u64,
    pub pid: i64,
    pub tid: i64,
    pub attrs: BTreeMap<String, String>,
    pub events: Vec<SpanEvent>,
    pub resource: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MetricRow {
    pub id: Identity,
    pub ts_ns: i64,
    pub name: String,
    pub kind: String,
    pub unit: String,
    pub value: f64,
    pub increase: f64,
    pub labels: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct HistogramRow {
    pub id: Identity,
    pub ts_ns: i64,
    pub name: String,
    pub unit: String,
    pub count: i64,
    pub sum: f64,
    pub scale: i8,
    pub bounds: Vec<f64>,
    pub counts_increase: Vec<u64>,
    pub zero_count_increase: u64,
    pub positive_offset: i32,
    pub negative_offset: i32,
    pub negative_counts_increase: Vec<u64>,
    pub labels: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeriesRow {
    pub id: Identity,
    pub name: String,
    pub kind: String,
    pub unit: String,
    pub labels: BTreeMap<String, String>,
    pub first_seen_ns: i64,
    pub last_seen_ns: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttributeRow {
    pub project: String,
    pub service: String,
    pub signal: SignalKind,
    pub scope: AttrScope,
    pub key: String,
    pub count: i64,
    pub examples: Vec<String>,
}

/// Complete in-memory telemetry dataset for the reference interpreter.
#[derive(Clone, Debug, Default)]
pub struct Dataset {
    pub logs: Vec<LogRow>,
    pub spans: Vec<SpanRow>,
    pub metrics: Vec<MetricRow>,
    pub histograms: Vec<HistogramRow>,
    pub series: Vec<SeriesRow>,
    pub attributes: Vec<AttributeRow>,
}

/// Runtime value in the reference interpreter.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Timestamp(i64),
    Duration(i64),
    Severity(u8),
    StringList(Vec<String>),
    Map(BTreeMap<String, String>),
    Events(Vec<SpanEvent>),
}

impl Value {
    #[must_use]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    #[must_use]
    pub const fn as_f64(&self) -> Option<f64> {
        match *self {
            Self::Int(v) | Self::Duration(v) | Self::Timestamp(v) => Some(v as f64),
            Self::Float(v) => Some(v),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_i64(&self) -> Option<i64> {
        match *self {
            Self::Int(v) | Self::Duration(v) | Self::Timestamp(v) => Some(v),
            Self::Float(v) if v.is_finite() => Some(v as i64),
            _ => None,
        }
    }

    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s),
            Self::Severity(n) => Some(Severity::from_number(*n).as_str()),
            _ => None,
        }
    }

    /// Normalizes a value for deterministic sorting and grouping keys.
    #[must_use]
    pub fn canonical_key(&self) -> ValueKey {
        match self {
            Self::Null => ValueKey::Null,
            Self::Bool(b) => ValueKey::Bool(*b),
            Self::Int(v) => ValueKey::Int(*v),
            Self::Timestamp(v) => ValueKey::Timestamp(*v),
            Self::Duration(v) => ValueKey::Duration(*v),
            Self::Float(v) => {
                // Canonicalize -0.0 to +0.0 and NaN to a single bit pattern.
                let norm = if *v == 0.0 {
                    0.0_f64.to_bits()
                } else if v.is_nan() {
                    f64::NAN.to_bits()
                } else {
                    v.to_bits()
                };
                ValueKey::Float(norm)
            }
            Self::Severity(n) => ValueKey::Severity(Severity::from_number(*n)),
            Self::String(s) => ValueKey::String(s.clone()),
            Self::StringList(v) => ValueKey::StringList(v.clone()),
            Self::Map(v) => ValueKey::Map(v.clone()),
            Self::Events(v) => ValueKey::Events(v.clone()),
        }
    }

    /// Converts to canonical output representation (e.g. `Severity(17)` -> `String("error")`).
    #[must_use]
    pub fn into_output(self) -> Self {
        match self {
            Self::Severity(n) => Self::String(Severity::from_number(n).as_str().to_owned()),
            other => other,
        }
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        self.canonical_key() == other.canonical_key()
    }
}

/// Totally ordered key for `GROUP BY`, `DISTINCT`, and `ORDER BY` (NULLS LAST).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ValueKey {
    Null,
    Bool(bool),
    Int(i64),
    Timestamp(i64),
    Duration(i64),
    Float(u64),
    Severity(Severity),
    String(String),
    StringList(Vec<String>),
    Map(BTreeMap<String, String>),
    Events(Vec<SpanEvent>),
}

impl Ord for ValueKey {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Null, Self::Null) => Ordering::Equal,
            (Self::Null, _) => Ordering::Greater,
            (_, Self::Null) => Ordering::Less,
            (Self::Bool(a), Self::Bool(b)) => a.cmp(b),
            (Self::Int(a), Self::Int(b))
            | (Self::Timestamp(a), Self::Timestamp(b))
            | (Self::Duration(a), Self::Duration(b)) => a.cmp(b),
            (Self::Float(a), Self::Float(b)) => f64::from_bits(*a).total_cmp(&f64::from_bits(*b)),
            (Self::Int(a), Self::Float(b)) => (*a as f64).total_cmp(&f64::from_bits(*b)),
            (Self::Float(a), Self::Int(b)) => f64::from_bits(*a).total_cmp(&(*b as f64)),
            (Self::Severity(a), Self::Severity(b)) => a.cmp(b),
            (Self::String(a), Self::String(b)) => a.cmp(b),
            (Self::StringList(a), Self::StringList(b)) => a.cmp(b),
            (Self::Map(a), Self::Map(b)) => a.cmp(b),
            (Self::Events(a), Self::Events(b)) => a.cmp(b),
            (a, b) => a.tag().cmp(&b.tag()),
        }
    }
}

impl PartialOrd for ValueKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl ValueKey {
    const fn tag(&self) -> u8 {
        match self {
            Self::Null => 11,
            Self::Bool(_) => 1,
            Self::Int(_) => 2,
            Self::Float(_) => 3,
            Self::Timestamp(_) => 4,
            Self::Duration(_) => 5,
            Self::Severity(_) => 6,
            Self::String(_) => 7,
            Self::StringList(_) => 8,
            Self::Map(_) => 9,
            Self::Events(_) => 10,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ColumnMeta {
    pub name: String,
    pub ty: ColumnType,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeWindow {
    pub from_ns: i64,
    pub to_ns: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueryResult {
    pub columns: Vec<ColumnMeta>,
    pub rows: Vec<Vec<Value>>,
    pub window: Option<TimeWindow>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvalError {
    pub message: String,
}

impl EvalError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for EvalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for EvalError {}

#[derive(Clone, Copy, Debug)]
pub struct EvalContext {
    pub now_ns: i64,
    /// Optional explicit window override (e.g. CLI `--since` / `--from`..`--to`).
    /// If `None` and the query has no `ts` bound, defaults to `[now_ns - 1h, now_ns]`.
    pub window: Option<TimeWindow>,
}

#[derive(Clone, Copy)]
enum RowRef<'a> {
    Log(&'a LogRow),
    Span(&'a SpanRow),
    Metric(&'a MetricRow),
    Histogram(&'a HistogramRow),
    Series(&'a SeriesRow),
    Attribute(&'a AttributeRow),
}

impl RowRef<'_> {
    const fn ts_ns(self) -> Option<i64> {
        match self {
            Self::Log(r) => Some(r.ts_ns),
            Self::Span(r) => Some(r.ts_ns),
            Self::Metric(r) => Some(r.ts_ns),
            Self::Histogram(r) => Some(r.ts_ns),
            Self::Series(_) | Self::Attribute(_) => None,
        }
    }

    fn column(self, name: &str) -> Result<Value, EvalError> {
        let lower = name.to_ascii_lowercase();
        match self {
            Self::Log(r) => Ok(match lower.as_str() {
                "project" => Value::String(r.id.project.clone()),
                "service" => Value::String(r.id.service.clone()),
                "env" => Value::String(r.id.env.clone()),
                "version" => Value::String(r.id.version.clone()),
                "host" => Value::String(r.id.host.clone()),
                "process" => Value::String(r.id.process.clone()),
                "container" => Value::String(r.id.container.clone()),
                "namespace" => Value::String(r.id.namespace.clone()),
                "pod" => {
                    let pod = r
                        .resource
                        .get("k8s.pod.name")
                        .cloned()
                        .unwrap_or_else(|| r.id.pod.clone());
                    Value::String(pod)
                }
                "ts" => Value::Timestamp(r.ts_ns),
                "observed_ts" => Value::Timestamp(r.observed_ts_ns),
                "severity" => Value::Severity(r.severity),
                "body" => Value::String(r.body.clone()),
                "event" => Value::String(r.event.clone()),
                "trace_id" => Value::String(format_trace_id(r.trace_id)),
                "span_id" => Value::String(format_span_id(r.span_id)),
                "pid" => Value::Int(r.pid),
                "tid" => Value::Int(r.tid),
                "attrs" => Value::Map(r.attrs.clone()),
                "resource" => Value::Map(r.resource.clone()),
                _ => return Err(EvalError::new(format!("unknown column '{name}' on logs"))),
            }),
            Self::Span(r) => Ok(match lower.as_str() {
                "project" => Value::String(r.id.project.clone()),
                "service" => Value::String(r.id.service.clone()),
                "env" => Value::String(r.id.env.clone()),
                "version" => Value::String(r.id.version.clone()),
                "host" => Value::String(r.id.host.clone()),
                "process" => Value::String(r.id.process.clone()),
                "container" => Value::String(r.id.container.clone()),
                "namespace" => Value::String(r.id.namespace.clone()),
                "pod" => {
                    let pod = r
                        .resource
                        .get("k8s.pod.name")
                        .cloned()
                        .unwrap_or_else(|| r.id.pod.clone());
                    Value::String(pod)
                }
                "ts" => Value::Timestamp(r.ts_ns),
                "duration" => Value::Duration(r.duration_ns),
                "name" => Value::String(r.name.clone()),
                "kind" => Value::String(SpanKind::from_u8(r.kind).as_str().to_owned()),
                "status" => Value::String(SpanStatus::from_u8(r.status).as_str().to_owned()),
                "status_message" => Value::String(r.status_message.clone()),
                "trace_id" => Value::String(format_trace_id(r.trace_id)),
                "span_id" => Value::String(format_span_id(r.span_id)),
                "parent_id" => Value::String(format_span_id(r.parent_id)),
                "pid" => Value::Int(r.pid),
                "tid" => Value::Int(r.tid),
                "attrs" => Value::Map(r.attrs.clone()),
                "events" => Value::Events(r.events.clone()),
                "resource" => Value::Map(r.resource.clone()),
                _ => return Err(EvalError::new(format!("unknown column '{name}' on spans"))),
            }),
            Self::Metric(r) => Ok(match lower.as_str() {
                "project" => Value::String(r.id.project.clone()),
                "service" => Value::String(r.id.service.clone()),
                "env" => Value::String(r.id.env.clone()),
                "version" => Value::String(r.id.version.clone()),
                "host" => Value::String(r.id.host.clone()),
                "process" => Value::String(r.id.process.clone()),
                "container" => Value::String(r.id.container.clone()),
                "namespace" => Value::String(r.id.namespace.clone()),
                "pod" => Value::String(r.id.pod.clone()),
                "ts" => Value::Timestamp(r.ts_ns),
                "name" => Value::String(r.name.clone()),
                "kind" => Value::String(r.kind.clone()),
                "unit" => Value::String(r.unit.clone()),
                "value" => Value::Float(r.value),
                "labels" => Value::Map(r.labels.clone()),
                _ => {
                    return Err(EvalError::new(format!(
                        "unknown column '{name}' on metrics"
                    )));
                }
            }),
            Self::Histogram(r) => Ok(match lower.as_str() {
                "project" => Value::String(r.id.project.clone()),
                "service" => Value::String(r.id.service.clone()),
                "env" => Value::String(r.id.env.clone()),
                "version" => Value::String(r.id.version.clone()),
                "host" => Value::String(r.id.host.clone()),
                "process" => Value::String(r.id.process.clone()),
                "container" => Value::String(r.id.container.clone()),
                "namespace" => Value::String(r.id.namespace.clone()),
                "pod" => Value::String(r.id.pod.clone()),
                "ts" => Value::Timestamp(r.ts_ns),
                "name" => Value::String(r.name.clone()),
                "unit" => Value::String(r.unit.clone()),
                "count" => Value::Int(r.count),
                "sum" => Value::Float(r.sum),
                "labels" => Value::Map(r.labels.clone()),
                "value" => {
                    return Err(EvalError::new(
                        "histogram 'value' column is only valid inside quantile(q, value)",
                    ));
                }
                _ => {
                    return Err(EvalError::new(format!(
                        "unknown column '{name}' on histograms"
                    )));
                }
            }),
            Self::Series(r) => Ok(match lower.as_str() {
                "project" => Value::String(r.id.project.clone()),
                "service" => Value::String(r.id.service.clone()),
                "env" => Value::String(r.id.env.clone()),
                "version" => Value::String(r.id.version.clone()),
                "host" => Value::String(r.id.host.clone()),
                "process" => Value::String(r.id.process.clone()),
                "container" => Value::String(r.id.container.clone()),
                "namespace" => Value::String(r.id.namespace.clone()),
                "pod" => Value::String(r.id.pod.clone()),
                "name" => Value::String(r.name.clone()),
                "kind" => Value::String(r.kind.clone()),
                "unit" => Value::String(r.unit.clone()),
                "first_seen" => Value::Timestamp(r.first_seen_ns),
                "last_seen" => Value::Timestamp(r.last_seen_ns),
                "labels" => Value::Map(r.labels.clone()),
                _ => return Err(EvalError::new(format!("unknown column '{name}' on series"))),
            }),
            Self::Attribute(r) => Ok(match lower.as_str() {
                "project" => Value::String(r.project.clone()),
                "service" => Value::String(r.service.clone()),
                "signal" => Value::String(r.signal.as_str().to_owned()),
                "scope" => Value::String(r.scope.as_str().to_owned()),
                "key" => Value::String(r.key.clone()),
                "count" => Value::Int(r.count),
                "examples" => Value::StringList(r.examples.clone()),
                _ => {
                    return Err(EvalError::new(format!(
                        "unknown column '{name}' on attributes"
                    )));
                }
            }),
        }
    }

    fn map_index(self, map_name: &str, key: &str) -> Result<Value, EvalError> {
        let lower = map_name.to_ascii_lowercase();
        let map = match (self, lower.as_str()) {
            (Self::Log(r), "attrs") => &r.attrs,
            (Self::Log(r), "resource") => &r.resource,
            (Self::Span(r), "attrs") => &r.attrs,
            (Self::Span(r), "resource") => &r.resource,
            (Self::Metric(r), "labels") => &r.labels,
            (Self::Histogram(r), "labels") => &r.labels,
            (Self::Series(r), "labels") => &r.labels,
            _ => {
                return Err(EvalError::new(format!(
                    "column '{map_name}' is not a map on this table"
                )));
            }
        };
        Ok(map
            .get(key)
            .map_or(Value::Null, |v| Value::String(v.clone())))
    }
}

#[must_use]
pub fn format_trace_id(bytes: [u8; 16]) -> String {
    use std::fmt::Write as _;
    let mut s = String::with_capacity(32);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[must_use]
pub fn format_span_id(id: u64) -> String {
    format!("{id:016x}")
}

/// Evaluates `query` over `dataset` under `ctx`.
pub fn eval_query(
    query: &Query,
    dataset: &Dataset,
    ctx: EvalContext,
) -> Result<QueryResult, EvalError> {
    let spec = table_spec(query.from);

    // Resolve time window for timestamped tables.
    let window = if spec.has_ts {
        Some(resolve_window(query, ctx))
    } else {
        None
    };

    let all_rows: Vec<RowRef<'_>> = match query.from {
        TableName::Logs => dataset.logs.iter().map(RowRef::Log).collect(),
        TableName::Spans => dataset.spans.iter().map(RowRef::Span).collect(),
        TableName::Metrics => dataset.metrics.iter().map(RowRef::Metric).collect(),
        TableName::Histograms => dataset.histograms.iter().map(RowRef::Histogram).collect(),
        TableName::Series => dataset.series.iter().map(RowRef::Series).collect(),
        TableName::Attributes => dataset.attributes.iter().map(RowRef::Attribute).collect(),
    };

    // Apply default time window if the query did not specify an explicit `ts` predicate.
    let explicit_ts = query.where_clause.as_ref().is_some_and(expr_mentions_ts);

    let mut filtered = Vec::new();
    for row in all_rows {
        if let (Some(w), Some(ts)) = (window, row.ts_ns())
            && (!explicit_ts || ctx.window.is_some())
            && !(ts >= w.from_ns && ts <= w.to_ns)
        {
            continue;
        }
        if let Some(ref pred) = query.where_clause {
            let val = eval_scalar(pred, row, ctx.now_ns)?;
            if !matches!(val, Value::Bool(true)) {
                continue;
            }
        }
        filtered.push(row);
    }

    // Gauge guard for rate()/increase() on metrics.
    if query.from == TableName::Metrics && query_uses_rate_or_increase(query) {
        for &row in &filtered {
            if let RowRef::Metric(m) = row
                && m.kind.eq_ignore_ascii_case(MetricKind::Gauge.as_str())
            {
                return Err(EvalError::new(format!(
                    "rate()/increase() cannot be applied to gauge metric '{}'; use avg(value) or last(value) instead",
                    m.name
                )));
            }
        }
    }

    // Build alias map for GROUP BY / ORDER BY resolution.
    let alias_map = build_alias_map(&query.select);
    let is_aggregate = !query.group_by.is_empty()
        || query.having.is_some()
        || query
            .select
            .iter()
            .any(|item| expr_contains_aggregate(&item.expr));

    let bucket_interval = find_group_time_bucket(&query.group_by, &query.select, &alias_map);
    let mut output_rows: Vec<(Vec<Value>, Vec<Value>)> = Vec::new();

    if is_aggregate {
        let mut groups: BTreeMap<Vec<ValueKey>, Vec<RowRef<'_>>> = BTreeMap::new();
        if query.group_by.is_empty() {
            groups.insert(Vec::new(), filtered);
        } else {
            for row in filtered {
                let mut key = Vec::with_capacity(query.group_by.len());
                for item in &query.group_by {
                    let expr = resolve_group_item(item, &query.select, &alias_map)?;
                    let v = eval_scalar(&expr, row, ctx.now_ns)?;
                    key.push(v.canonical_key());
                }
                groups.entry(key).or_default().push(row);
            }
        }

        for (group_key, rows) in groups {
            let bucket_ts =
                extract_bucket_ts(&group_key, &query.group_by, &query.select, &alias_map);
            let group_ctx = GroupCtx {
                rows: &rows,
                now_ns: ctx.now_ns,
                window,
                bucket_interval,
                bucket_ts,
            };
            if let Some(ref having) = query.having {
                let keep = eval_aggregate(having, &group_ctx, &alias_map)?;
                if !matches!(keep, Value::Bool(true)) {
                    continue;
                }
            }
            let mut projected = Vec::with_capacity(query.select.len());
            for item in &query.select {
                projected.push(eval_aggregate(&item.expr, &group_ctx, &alias_map)?);
            }
            let sort_vals =
                eval_order_values_agg(&query.order_by, &projected, &group_ctx, &alias_map)?;
            output_rows.push((projected, sort_vals));
        }
    } else {
        for row in filtered {
            let mut projected = Vec::with_capacity(query.select.len());
            for item in &query.select {
                projected.push(eval_scalar(&item.expr, row, ctx.now_ns)?);
            }
            let sort_vals =
                eval_order_values_scalar(&query.order_by, &projected, row, ctx.now_ns, &alias_map)?;
            output_rows.push((projected, sort_vals));
        }
    }

    if query.distinct {
        let mut seen = BTreeSet::new();
        output_rows.retain(|(proj, _)| {
            let key: Vec<ValueKey> = proj.iter().map(Value::canonical_key).collect();
            seen.insert(key)
        });
    }

    if !query.order_by.is_empty() {
        output_rows.sort_by(|a, b| compare_sort_keys(&a.1, &b.1, &query.order_by));
    }

    let offset = usize::try_from(query.offset.unwrap_or(0)).unwrap_or(usize::MAX);
    let mut rows: Vec<Vec<Value>> = output_rows
        .into_iter()
        .skip(offset)
        .map(|(proj, _)| proj.into_iter().map(Value::into_output).collect())
        .collect();
    if let Some(limit) = query.limit {
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        rows.truncate(limit);
    }

    let columns = query
        .select
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let name = item
                .alias
                .clone()
                .unwrap_or_else(|| default_column_name(&item.expr, i));
            let ty = infer_output_type(&item.expr, query.from);
            ColumnMeta { name, ty }
        })
        .collect();

    Ok(QueryResult {
        columns,
        rows,
        window,
    })
}

fn build_alias_map(select: &[SelectItem]) -> BTreeMap<String, Expr> {
    let mut map = BTreeMap::new();
    for item in select {
        if let Some(ref alias) = item.alias {
            map.insert(alias.to_ascii_lowercase(), item.expr.clone());
        }
    }
    map
}

fn resolve_group_item(
    item: &GroupItem,
    select: &[SelectItem],
    aliases: &BTreeMap<String, Expr>,
) -> Result<Expr, EvalError> {
    match item {
        GroupItem::Ordinal(ord, _) => {
            let idx = usize::try_from(*ord)
                .ok()
                .and_then(|v| v.checked_sub(1))
                .ok_or_else(|| EvalError::new(format!("invalid GROUP BY ordinal {ord}")))?;
            select
                .get(idx)
                .map(|s| s.expr.clone())
                .ok_or_else(|| EvalError::new(format!("GROUP BY ordinal {ord} out of range")))
        }
        GroupItem::Expr(expr) => {
            if let ExprKind::Column(name) = &expr.kind
                && let Some(aliased) = aliases.get(&name.to_ascii_lowercase())
            {
                return Ok(aliased.clone());
            }
            Ok(expr.clone())
        }
    }
}

fn find_group_time_bucket(
    group_by: &[GroupItem],
    select: &[SelectItem],
    aliases: &BTreeMap<String, Expr>,
) -> Option<i64> {
    for item in group_by {
        let Ok(expr) = resolve_group_item(item, select, aliases) else {
            continue;
        };
        if let Some(iv) = extract_time_bucket_interval(&expr) {
            return Some(iv);
        }
    }
    None
}

fn extract_bucket_ts(
    group_key: &[ValueKey],
    group_by: &[GroupItem],
    select: &[SelectItem],
    aliases: &BTreeMap<String, Expr>,
) -> Option<i64> {
    for (idx, item) in group_by.iter().enumerate() {
        let Ok(expr) = resolve_group_item(item, select, aliases) else {
            continue;
        };
        if extract_time_bucket_interval(&expr).is_some()
            && let Some(ValueKey::Timestamp(ts)) = group_key.get(idx)
        {
            return Some(*ts);
        }
    }
    None
}

fn extract_time_bucket_interval(expr: &Expr) -> Option<i64> {
    if let ExprKind::Function { name, args, .. } = &expr.kind
        && name.eq_ignore_ascii_case("time_bucket")
        && args.len() == 2
    {
        match &args[1].kind {
            ExprKind::Literal(Literal::String(s)) => Interval::parse(s).ok().map(|i| i.nanos),
            ExprKind::Literal(Literal::Interval(iv)) => Some(iv.nanos),
            _ => None,
        }
    } else {
        None
    }
}

/// Resolves the effective `[from_ns, to_ns]` window for a query.
#[must_use]
pub fn resolve_window(query: &Query, ctx: EvalContext) -> TimeWindow {
    if let Some(w) = ctx.window {
        return w;
    }
    let mut from_ns: Option<i64> = None;
    let mut to_ns: Option<i64> = None;
    if let Some(ref pred) = query.where_clause {
        extract_ts_bounds(pred, ctx.now_ns, &mut from_ns, &mut to_ns);
    }
    let to = to_ns.unwrap_or(ctx.now_ns);
    let from = from_ns.unwrap_or_else(|| to.saturating_sub(Interval::HOUR));
    TimeWindow {
        from_ns: from,
        to_ns: to,
    }
}

fn extract_ts_bounds(expr: &Expr, now_ns: i64, from_ns: &mut Option<i64>, to_ns: &mut Option<i64>) {
    match &expr.kind {
        ExprKind::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => {
            extract_ts_bounds(left, now_ns, from_ns, to_ns);
            extract_ts_bounds(right, now_ns, from_ns, to_ns);
        }
        ExprKind::Binary { left, op, right } => {
            let is_left_ts =
                matches!(&left.kind, ExprKind::Column(c) if c.eq_ignore_ascii_case("ts"));
            let is_right_ts =
                matches!(&right.kind, ExprKind::Column(c) if c.eq_ignore_ascii_case("ts"));
            if is_left_ts && let Some(v) = eval_const_ts(right, now_ns) {
                match op {
                    BinaryOp::Gt | BinaryOp::Gte => {
                        *from_ns = Some(from_ns.map_or(v, |prev| prev.max(v)));
                    }
                    BinaryOp::Lt | BinaryOp::Lte => {
                        *to_ns = Some(to_ns.map_or(v, |prev| prev.min(v)));
                    }
                    BinaryOp::Eq => {
                        *from_ns = Some(v);
                        *to_ns = Some(v);
                    }
                    _ => {}
                }
            } else if is_right_ts && let Some(v) = eval_const_ts(left, now_ns) {
                match op {
                    BinaryOp::Lt | BinaryOp::Lte => {
                        *from_ns = Some(from_ns.map_or(v, |prev| prev.max(v)));
                    }
                    BinaryOp::Gt | BinaryOp::Gte => {
                        *to_ns = Some(to_ns.map_or(v, |prev| prev.min(v)));
                    }
                    BinaryOp::Eq => {
                        *from_ns = Some(v);
                        *to_ns = Some(v);
                    }
                    _ => {}
                }
            }
        }
        ExprKind::Between {
            expr,
            low,
            high,
            negated: false,
        } if matches!(&expr.kind, ExprKind::Column(c) if c.eq_ignore_ascii_case("ts")) => {
            if let Some(lo) = eval_const_ts(low, now_ns) {
                *from_ns = Some(from_ns.map_or(lo, |prev| prev.max(lo)));
            }
            if let Some(hi) = eval_const_ts(high, now_ns) {
                *to_ns = Some(to_ns.map_or(hi, |prev| prev.min(hi)));
            }
        }
        _ => {}
    }
}

#[must_use]
pub fn eval_const_ts(expr: &Expr, now_ns: i64) -> Option<i64> {
    match &expr.kind {
        ExprKind::Function { name, args, .. }
            if name.eq_ignore_ascii_case("now") && args.is_empty() =>
        {
            Some(now_ns)
        }
        ExprKind::Literal(Literal::Int(v)) => Some(*v),
        ExprKind::Literal(Literal::String(s)) => parse_rfc3339_ns(s),
        ExprKind::Binary { left, op, right } => {
            let base = eval_const_ts(left, now_ns)?;
            let delta = match &right.kind {
                ExprKind::Literal(Literal::Interval(iv)) => iv.nanos,
                _ => return None,
            };
            match op {
                BinaryOp::Sub => Some(base.saturating_sub(delta)),
                BinaryOp::Add => Some(base.saturating_add(delta)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Minimal RFC 3339 UTC parser (e.g. `2026-12-11T12:00:00Z` or `.123456789Z`) returning Unix ns.
#[must_use]
pub fn parse_rfc3339_ns(s: &str) -> Option<i64> {
    let s = s.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    if bytes[4] != b'-' {
        return None;
    }
    let month: u32 = s.get(5..7)?.parse().ok()?;
    if bytes[7] != b'-' {
        return None;
    }
    let day: u32 = s.get(8..10)?.parse().ok()?;
    if bytes[10] != b'T' && bytes[10] != b't' && bytes[10] != b' ' {
        return None;
    }
    let hour: u32 = s.get(11..13)?.parse().ok()?;
    if bytes[13] != b':' {
        return None;
    }
    let min: u32 = s.get(14..16)?.parse().ok()?;
    if bytes[16] != b':' {
        return None;
    }
    let sec: u32 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }

    let mut rest = s.get(19..)?;
    let mut frac_ns: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_len = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if digits_len == 0 {
            return None;
        }
        let frac_str = &after_dot[..digits_len.min(9)];
        let mut val: i64 = frac_str.parse().ok()?;
        for _ in frac_str.len()..9 {
            val *= 10;
        }
        frac_ns = val;
        rest = &after_dot[digits_len..];
    }

    let tz_offset_secs: i64 = if rest == "Z" || rest == "z" || rest.is_empty() {
        0
    } else if rest.len() == 6 && (rest.starts_with('+') || rest.starts_with('-')) {
        let sign = if rest.starts_with('+') { 1_i64 } else { -1_i64 };
        let th: i64 = rest.get(1..3)?.parse().ok()?;
        if rest.as_bytes()[3] != b':' {
            return None;
        }
        let tm: i64 = rest.get(4..6)?.parse().ok()?;
        sign * (th * 3600 + tm * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day);
    let secs = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3600 + i64::from(min) * 60 + i64::from(sec))?
        .checked_sub(tz_offset_secs)?;
    secs.checked_mul(1_000_000_000)?.checked_add(frac_ns)
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
const fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

#[must_use]
pub fn expr_mentions_ts(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Column(c) => c.eq_ignore_ascii_case("ts"),
        ExprKind::Unary { expr, .. }
        | ExprKind::IsNull { expr, .. }
        | ExprKind::Cast { expr, .. } => expr_mentions_ts(expr),
        ExprKind::Binary { left, right, .. } => expr_mentions_ts(left) || expr_mentions_ts(right),
        ExprKind::Between {
            expr, low, high, ..
        } => expr_mentions_ts(expr) || expr_mentions_ts(low) || expr_mentions_ts(high),
        ExprKind::InList { expr, list, .. } => {
            expr_mentions_ts(expr) || list.iter().any(expr_mentions_ts)
        }
        ExprKind::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_mentions_ts)
                || branches
                    .iter()
                    .any(|b| expr_mentions_ts(&b.when) || expr_mentions_ts(&b.then))
                || else_expr.as_deref().is_some_and(expr_mentions_ts)
        }
        ExprKind::Function { args, filter, .. } => {
            args.iter().any(expr_mentions_ts) || filter.as_deref().is_some_and(expr_mentions_ts)
        }
        ExprKind::Literal(_) | ExprKind::MapIndex { .. } => false,
    }
}

#[must_use]
pub fn expr_contains_aggregate(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Function {
            name, args, filter, ..
        } => {
            crate::catalog::function_spec(name).is_some_and(|f| f.is_aggregate)
                || args.iter().any(expr_contains_aggregate)
                || filter.as_deref().is_some_and(expr_contains_aggregate)
        }
        ExprKind::Unary { expr, .. }
        | ExprKind::IsNull { expr, .. }
        | ExprKind::Cast { expr, .. } => expr_contains_aggregate(expr),
        ExprKind::Binary { left, right, .. } => {
            expr_contains_aggregate(left) || expr_contains_aggregate(right)
        }
        ExprKind::Between {
            expr, low, high, ..
        } => {
            expr_contains_aggregate(expr)
                || expr_contains_aggregate(low)
                || expr_contains_aggregate(high)
        }
        ExprKind::InList { expr, list, .. } => {
            expr_contains_aggregate(expr) || list.iter().any(expr_contains_aggregate)
        }
        ExprKind::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_contains_aggregate)
                || branches
                    .iter()
                    .any(|b| expr_contains_aggregate(&b.when) || expr_contains_aggregate(&b.then))
                || else_expr.as_deref().is_some_and(expr_contains_aggregate)
        }
        ExprKind::Literal(_) | ExprKind::Column(_) | ExprKind::MapIndex { .. } => false,
    }
}

fn query_uses_rate_or_increase(query: &Query) -> bool {
    query
        .select
        .iter()
        .any(|s| expr_uses_rate_or_increase(&s.expr))
        || query
            .having
            .as_ref()
            .is_some_and(expr_uses_rate_or_increase)
        || query.order_by.iter().any(|o| match &o.expr {
            OrderExpr::Expr(e) => expr_uses_rate_or_increase(e),
            OrderExpr::Ordinal(_) => false,
        })
}

fn expr_uses_rate_or_increase(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Function {
            name, args, filter, ..
        } => {
            name.eq_ignore_ascii_case("rate")
                || name.eq_ignore_ascii_case("increase")
                || args.iter().any(expr_uses_rate_or_increase)
                || filter.as_deref().is_some_and(expr_uses_rate_or_increase)
        }
        ExprKind::Unary { expr, .. }
        | ExprKind::IsNull { expr, .. }
        | ExprKind::Cast { expr, .. } => expr_uses_rate_or_increase(expr),
        ExprKind::Binary { left, right, .. } => {
            expr_uses_rate_or_increase(left) || expr_uses_rate_or_increase(right)
        }
        ExprKind::Between {
            expr, low, high, ..
        } => {
            expr_uses_rate_or_increase(expr)
                || expr_uses_rate_or_increase(low)
                || expr_uses_rate_or_increase(high)
        }
        ExprKind::InList { expr, list, .. } => {
            expr_uses_rate_or_increase(expr) || list.iter().any(expr_uses_rate_or_increase)
        }
        ExprKind::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_uses_rate_or_increase)
                || branches.iter().any(|b| {
                    expr_uses_rate_or_increase(&b.when) || expr_uses_rate_or_increase(&b.then)
                })
                || else_expr.as_deref().is_some_and(expr_uses_rate_or_increase)
        }
        ExprKind::Literal(_) | ExprKind::Column(_) | ExprKind::MapIndex { .. } => false,
    }
}

mod eval;
pub use eval::sql_like;
use eval::{
    GroupCtx, compare_sort_keys, default_column_name, eval_aggregate, eval_order_values_agg,
    eval_order_values_scalar, eval_scalar, infer_output_type,
};
