//! Columnar row packing, waterfall span nesting, and custom-plugin table input builders.

use std::collections::BTreeMap;

use super::{ColumnSpec, DataResult, RowsData};
use crate::selection::TimeIntervalNs;
use crate::tree::tree_to_columnar;
use crate::{Column, ColumnData, Error, HostValue, Table};
pub(super) fn flat_cell(value: &serde_json::Value) -> HostValue {
    match value {
        serde_json::Value::Null => HostValue::Null,
        serde_json::Value::Bool(b) => HostValue::Bool(*b),
        serde_json::Value::Number(n) => HostValue::Num(n.as_f64().unwrap_or(0.0)),
        serde_json::Value::String(s) => HostValue::Str(s.clone()),
        serde_json::Value::Array(items) => {
            if items.iter().all(serde_json::Value::is_string) {
                HostValue::List(
                    items
                        .iter()
                        .filter_map(|v| v.as_str().map(|s| HostValue::Str(s.to_owned())))
                        .collect(),
                )
            } else {
                HostValue::Str(value.to_string())
            }
        }
        serde_json::Value::Object(_) => HostValue::Str(value.to_string()),
    }
}

pub(super) fn parse_number(value: &serde_json::Value, role: &str) -> Result<f64, Error> {
    let n = match value {
        serde_json::Value::Number(n) => n.as_f64(),
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                trimmed.parse::<f64>().ok()
            }
        }
        _ => None,
    };
    match n {
        Some(v) if v.is_finite() => Ok(v),
        _ => Err(Error::Invalid(format!("Expected a finite {role}"))),
    }
}

/// Parses a JSON integer or decimal string timestamp as exact `i128` nanoseconds
/// without `f64` precision loss above `2^53 - 1`.
#[must_use]
pub fn parse_timestamp_i128(value: &serde_json::Value) -> Option<i128> {
    parse_i128_value(value)
}

/// Filters `data` to rows whose `time_col` timestamp falls strictly in the
/// half-open `i128` interval `[interval.from_ns, interval.to_ns)`.
#[must_use]
pub fn filter_rows_by_interval(
    data: &RowsData,
    time_col: usize,
    interval: TimeIntervalNs,
) -> RowsData {
    let rows = data
        .rows
        .iter()
        .filter(|row| {
            row.get(time_col)
                .and_then(parse_i128_value)
                .is_some_and(|ts| interval.contains(ts))
        })
        .cloned()
        .collect();
    RowsData {
        columns: data.columns.clone(),
        rows,
        from_ns: Some(interval.from_ns.to_string()),
        to_ns: Some(interval.to_ns.to_string()),
        resolution: data.resolution.clone(),
        truncated: data.truncated,
    }
}

/// Input point for cumulative/delta counter series normalization.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CounterSample {
    pub ts_ns: i128,
    pub start_ts_ns: Option<i128>,
    pub value: f64,
    pub is_delta: bool,
}

/// Normalizes cumulative or delta counter samples into non-negative increases.
///
/// Handles counter resets (`value < prev` or `start_ts_ns` change) without
/// emitting negative deltas.
#[must_use]
pub fn normalize_counter_series(samples: &[CounterSample]) -> Vec<(i128, f64)> {
    let mut ordered: Vec<(usize, CounterSample)> = samples.iter().copied().enumerate().collect();
    ordered.sort_by(|a, b| a.1.ts_ns.cmp(&b.1.ts_ns).then_with(|| a.0.cmp(&b.0)));

    let mut out = Vec::with_capacity(ordered.len());
    let mut prev_val: Option<f64> = None;
    let mut prev_start: Option<i128> = None;
    for (_, s) in ordered {
        if !s.value.is_finite() {
            continue;
        }
        let delta = if s.is_delta {
            s.value.max(0.0)
        } else {
            let reset =
                prev_start.is_some() && s.start_ts_ns.is_some() && prev_start != s.start_ts_ns;
            let inc = match prev_val {
                None => s.value.max(0.0),
                Some(_) if reset => s.value.max(0.0),
                Some(prev) if s.value < prev => s.value.max(0.0),
                Some(prev) => s.value - prev,
            };
            prev_val = Some(s.value.max(0.0));
            prev_start = s.start_ts_ns;
            inc
        };
        out.push((s.ts_ns, delta));
    }
    out
}

/// Materialized histogram bucket `(lower, upper]` with exact count and display label.
#[derive(Clone, Debug, PartialEq)]
pub struct HistogramBucket {
    pub lower: f64,
    pub upper: f64,
    pub count: u64,
    pub label: String,
}

/// Formats a histogram bucket `(lower, upper]` with an optional unit (e.g. `"(250, 500] ms"`).
#[must_use]
pub fn format_bucket_label(lower: f64, upper: f64, unit: &str) -> String {
    let fmt_bound = |v: f64| -> String {
        if v == f64::NEG_INFINITY {
            "-inf".to_owned()
        } else if v == f64::INFINITY {
            "+inf".to_owned()
        } else if (v - v.round()).abs() < 1e-9 && v.abs() < 1e12 {
            #[expect(clippy::cast_possible_truncation, reason = "bounded integer-like f64")]
            {
                format!("{}", v.round() as i64)
            }
        } else {
            format!("{v:.3}")
                .trim_end_matches('0')
                .trim_end_matches('.')
                .to_owned()
        }
    };
    let core = if lower.is_infinite() && lower.is_sign_negative() {
        format!("(-inf, {}]", fmt_bound(upper))
    } else if upper.is_infinite() && upper.is_sign_positive() {
        format!("({}, +inf)", fmt_bound(lower))
    } else {
        format!("({}, {}]", fmt_bound(lower), fmt_bound(upper))
    };
    if unit.is_empty() {
        core
    } else {
        format!("{core} {unit}")
    }
}

/// Materializes explicit-bucket histogram counts into [`HistogramBucket`] entries.
#[must_use]
pub fn explicit_histogram_buckets(
    bounds: &[f64],
    counts: &[u64],
    unit: &str,
) -> Vec<HistogramBucket> {
    let cap = counts.len().min(bounds.len().saturating_add(1));
    let mut out = Vec::with_capacity(cap);
    for (idx, &count) in counts.iter().take(cap).enumerate() {
        let upper = bounds.get(idx).copied().unwrap_or(f64::INFINITY);
        let lower = if idx == 0 {
            if upper < 0.0 || !upper.is_finite() {
                f64::NEG_INFINITY
            } else {
                0.0
            }
        } else {
            bounds.get(idx - 1).copied().unwrap_or(f64::NEG_INFINITY)
        };
        out.push(HistogramBucket {
            lower,
            upper,
            count,
            label: format_bucket_label(lower, upper, unit),
        });
    }
    out
}

/// Materializes an `OTel` exponential histogram into [`HistogramBucket`] entries
/// using `base = 2^(2^(-scale))`, clamping `scale` to `[-10, 20]`.
#[must_use]
pub fn exponential_histogram_buckets(
    scale: i8,
    zero_count: u64,
    positive_offset: i32,
    positive_counts: &[u64],
    negative_offset: i32,
    negative_counts: &[u64],
    unit: &str,
) -> Vec<HistogramBucket> {
    let clamped_scale = i32::from(scale.clamp(-10, 20));
    let base = 2.0_f64.powi(-clamped_scale).exp2();
    let mut out = Vec::new();
    for (i, &count) in negative_counts.iter().enumerate().rev() {
        if count == 0 {
            continue;
        }
        let Ok(idx_i32) = i32::try_from(i) else {
            continue;
        };
        let exp = negative_offset.saturating_add(idx_i32);
        let lo = -base.powi(exp.saturating_add(1));
        let hi = -base.powi(exp);
        if lo.is_finite() && hi.is_finite() {
            out.push(HistogramBucket {
                lower: lo,
                upper: hi,
                count,
                label: format_bucket_label(lo, hi, unit),
            });
        }
    }
    if zero_count > 0 {
        out.push(HistogramBucket {
            lower: 0.0,
            upper: 0.0,
            count: zero_count,
            label: format_bucket_label(0.0, 0.0, unit),
        });
    }
    for (i, &count) in positive_counts.iter().enumerate() {
        if count == 0 {
            continue;
        }
        let Ok(idx_i32) = i32::try_from(i) else {
            continue;
        };
        let exp = positive_offset.saturating_add(idx_i32);
        let lo = base.powi(exp);
        let hi = base.powi(exp.saturating_add(1));
        if lo.is_finite() && hi.is_finite() {
            out.push(HistogramBucket {
                lower: lo,
                upper: hi,
                count,
                label: format_bucket_label(lo, hi, unit),
            });
        }
    }
    out
}

/// Converts [`HistogramBucket`] entries into [`RowsData`] ready for `Projection::Histogram`.
#[must_use]
pub fn histogram_buckets_to_rows(
    buckets: &[HistogramBucket],
    unit: &str,
    interval: Option<TimeIntervalNs>,
) -> RowsData {
    let mut finite_uppers: Vec<f64> = buckets
        .iter()
        .filter_map(|b| b.upper.is_finite().then_some(b.upper))
        .collect();
    finite_uppers.sort_by(f64::total_cmp);
    finite_uppers.dedup();
    let overflow_step = if finite_uppers.len() >= 2 {
        let min_gap = finite_uppers
            .windows(2)
            .map(|w| w[1] - w[0])
            .filter(|g| *g > 0.0 && g.is_finite())
            .fold(f64::INFINITY, f64::min);
        if min_gap.is_finite() { min_gap } else { 1.0 }
    } else if let Some(&last) = finite_uppers.last() {
        (last.abs() * 0.25).max(1.0)
    } else {
        1.0
    };
    let last_finite = finite_uppers.last().copied().unwrap_or(0.0);

    let mut rows = Vec::with_capacity(buckets.len());
    for b in buckets {
        let rep = if b.upper.is_finite() {
            b.upper
        } else if b.lower.is_finite() {
            b.lower.max(last_finite) + overflow_step
        } else {
            last_finite + overflow_step
        };
        rows.push(vec![serde_json::json!(rep), serde_json::json!(b.count)]);
    }
    RowsData {
        columns: vec![
            ColumnSpec {
                name: "bucket".to_owned(),
                col_type: "f64".to_owned(),
                unit: (!unit.is_empty()).then(|| unit.to_owned()),
            },
            ColumnSpec {
                name: "count".to_owned(),
                col_type: "u64".to_owned(),
                unit: None,
            },
        ],
        rows,
        from_ns: interval.map(|iv| iv.from_ns.to_string()),
        to_ns: interval.map(|iv| iv.to_ns.to_string()),
        resolution: None,
        truncated: false,
    }
}

fn parse_i128_value(value: &serde_json::Value) -> Option<i128> {
    match value {
        serde_json::Value::String(s) => {
            let bytes = s.as_bytes();
            if bytes.is_empty() {
                return None;
            }
            let digits = if bytes[0] == b'-' { &bytes[1..] } else { bytes };
            if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
                return None;
            }
            s.parse::<i128>().ok()
        }
        serde_json::Value::Number(n) => n
            .as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from)),
        _ => None,
    }
}

/// Subtracts epoch origin in `i128` nanoseconds before converting to `f64` so
/// timestamps above `2^53 - 1` lose no precision.
pub(super) fn time_difference(
    value: &serde_json::Value,
    origin: &serde_json::Value,
) -> Result<f64, Error> {
    if let (Some(a), Some(b)) = (parse_i128_value(value), parse_i128_value(origin)) {
        let diff = a
            .checked_sub(b)
            .ok_or_else(|| Error::Invalid("timestamp difference overflows i128".to_owned()))?;
        #[expect(
            clippy::cast_precision_loss,
            reason = "relative offset after i128 epoch subtraction fits chart f64 precision"
        )]
        return Ok(diff as f64);
    }
    Ok(parse_number(value, "time")? - parse_number(origin, "time")?)
}

fn host_as_i128(value: &HostValue) -> Option<i128> {
    match value {
        HostValue::Int(i) => Some(*i),
        HostValue::Wide(u) => i128::try_from(*u).ok(),
        HostValue::Str(s) if is_int_str(s) => s.parse::<i128>().ok(),
        _ => None,
    }
}

pub(super) fn host_time_difference(value: &HostValue, origin: &HostValue) -> Result<f64, Error> {
    if let (Some(ai), Some(bi)) = (host_as_i128(value), host_as_i128(origin)) {
        let diff = ai
            .checked_sub(bi)
            .ok_or_else(|| Error::Invalid("timestamp difference overflows i128".to_owned()))?;
        #[expect(
            clippy::cast_precision_loss,
            reason = "relative offset after i128 epoch subtraction fits chart f64 precision"
        )]
        return Ok(diff as f64);
    }
    Ok(host_to_number(value, "time")? - host_to_number(origin, "time")?)
}

fn is_int_str(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() {
        return false;
    }
    let digits = if b[0] == b'-' { &b[1..] } else { b };
    !digits.is_empty() && digits.iter().all(u8::is_ascii_digit)
}

pub(super) fn host_to_number(value: &HostValue, role: &str) -> Result<f64, Error> {
    let n = match value {
        HostValue::Num(v) => Some(*v),
        #[expect(clippy::cast_precision_loss, reason = "numeric cell conversion to f64")]
        HostValue::Int(v) => Some(*v as f64),
        #[expect(clippy::cast_precision_loss, reason = "numeric cell conversion to f64")]
        HostValue::Wide(v) => Some(*v as f64),
        HostValue::Str(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                t.parse::<f64>().ok()
            }
        }
        _ => None,
    };
    match n {
        Some(v) if v.is_finite() => Ok(v),
        _ => Err(Error::Invalid(format!("Expected a finite {role}"))),
    }
}

pub(super) fn host_as_string(v: &HostValue) -> String {
    match v {
        HostValue::Bool(b) => b.to_string(),
        HostValue::Num(n) => n.to_string(),
        HostValue::Int(i) => i.to_string(),
        HostValue::Wide(u) => u.to_string(),
        HostValue::Str(s) => s.clone(),
        _ => String::new(),
    }
}

pub(super) fn spacing(xs: &[f64]) -> f64 {
    let mut stride = f64::INFINITY;
    for pair in xs.windows(2) {
        let gap = pair[1] - pair[0];
        if gap > 0.0 && gap < stride {
            stride = gap;
        }
    }
    if stride.is_finite() { stride } else { 1.0 }
}

fn is_all_zeros(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b == b'0')
}

pub(super) type ProjectedRow = BTreeMap<String, HostValue>;

pub(super) fn window_rows(
    data: &RowsData,
    indices: &[usize],
    bindings: &BTreeMap<String, usize>,
) -> Result<Vec<ProjectedRow>, Error> {
    let mut out = Vec::with_capacity(indices.len());
    for &i in indices {
        let values = data.rows.get(i).map_or(&[][..], Vec::as_slice);
        let mut row = BTreeMap::new();
        for (role, &col) in bindings {
            let raw = values.get(col).unwrap_or(&serde_json::Value::Null);
            let value = if !raw.is_null()
                && matches!(role.as_str(), "value" | "duration" | "bucket" | "count")
            {
                HostValue::Num(parse_number(raw, role)?)
            } else if role == "time"
                && let serde_json::Value::Number(n) = raw
                && let Some(int_ns) = n
                    .as_i64()
                    .map(i128::from)
                    .or_else(|| n.as_u64().map(i128::from))
                && int_ns.unsigned_abs() > (1_u128 << 53) - 1
            {
                HostValue::Int(int_ns)
            } else {
                flat_cell(raw)
            };
            if role == "bucket" && matches!(value, HostValue::Null) {
                return Err(Error::Invalid("Missing bucket boundary".to_owned()));
            }
            if matches!(role.as_str(), "duration" | "count") {
                let numeric_val = match &value {
                    HostValue::Num(v) => *v,
                    HostValue::Null => 0.0,
                    _ => host_to_number(&value, role).unwrap_or(0.0),
                };
                if numeric_val < 0.0 {
                    return Err(Error::Invalid(format!("Negative {role}")));
                }
            }
            row.insert(role.clone(), value);
        }
        out.push(row);
    }
    Ok(out)
}

pub(super) fn nest_waterfall(rows: &mut [ProjectedRow]) -> Result<Vec<usize>, Error> {
    let make_id = |r: &ProjectedRow, key: &str| -> String {
        let trace = r.get("trace").map_or_else(String::new, host_as_string);
        let id = r.get(key).map_or_else(String::new, host_as_string);
        format!("{trace}/{id}")
    };

    let mut spans: BTreeMap<String, usize> = BTreeMap::new();
    for (i, r) in rows.iter().enumerate() {
        let key = make_id(r, "span");
        if spans.insert(key, i).is_some() {
            return Err(Error::Invalid("waterfall: duplicate span IDs".to_owned()));
        }
    }

    let mut children: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut roots: Vec<usize> = Vec::new();
    for (i, r) in rows.iter_mut().enumerate() {
        let parent_is_null = matches!(r.get("parent"), None | Some(HostValue::Null));
        let parent = if parent_is_null {
            None
        } else {
            spans.get(&make_id(r, "parent")).copied()
        };
        if let Some(parent) = parent {
            children.entry(parent).or_default().push(i);
        } else {
            roots.push(i);
            let orphan = r.get("parent").is_some_and(|p| match p {
                HostValue::Null => false,
                HostValue::Str(s) => !s.is_empty() && !is_all_zeros(s),
                _ => {
                    let s = host_as_string(p);
                    !s.is_empty() && !is_all_zeros(&s)
                }
            });
            r.insert("orphan".to_owned(), HostValue::Bool(orphan));
        }
    }

    let x_of = |rows: &[ProjectedRow], idx: usize| -> f64 {
        rows.get(idx)
            .and_then(|r| r.get("x"))
            .and_then(|v| match v {
                HostValue::Num(n) => Some(*n),
                _ => None,
            })
            .unwrap_or(0.0)
    };

    for siblings in children.values_mut() {
        siblings.sort_by(|&a, &b| x_of(rows, a).total_cmp(&x_of(rows, b)));
    }
    roots.sort_by(|&a, &b| x_of(rows, a).total_cmp(&x_of(rows, b)));

    let mut order = Vec::with_capacity(rows.len());
    let mut visited = vec![false; rows.len()];
    let mut stack: Vec<(usize, usize)> = roots.iter().rev().map(|&i| (i, 0)).collect();
    while let Some((idx, depth)) = stack.pop() {
        if visited[idx] {
            return Err(Error::Invalid("waterfall: cyclic span parents".to_owned()));
        }
        visited[idx] = true;
        #[expect(clippy::cast_precision_loss, reason = "span depth fits in f64")]
        rows[idx].insert("depth".to_owned(), HostValue::Num(depth as f64));
        order.push(idx);
        if let Some(kids) = children.get(&idx) {
            for &child in kids.iter().rev() {
                stack.push((child, depth + 1));
            }
        }
    }
    if order.len() != rows.len() {
        return Err(Error::Invalid("waterfall: cyclic span parents".to_owned()));
    }
    Ok(order)
}

/// Packs homogeneous projected rows into a columnar [`Table`] (`HostValue::Table`),
/// inferring tight column storage (`F64`, `Bool`, `Str`, `Nulls`, or `Any`).
pub(super) fn pack_rows_table(rows: &[ProjectedRow], col_names: &[&str]) -> Table {
    let n = rows.len();
    let mut columns = Vec::with_capacity(col_names.len());
    for &name in col_names {
        let mut saw_f64 = false;
        let mut saw_bool = false;
        let mut saw_str = false;
        let mut saw_other = false;
        let mut any_null = false;
        for row in rows {
            match row.get(name) {
                None | Some(HostValue::Null) => any_null = true,
                Some(HostValue::Num(_)) => saw_f64 = true,
                Some(HostValue::Bool(_)) => saw_bool = true,
                Some(HostValue::Str(_)) => saw_str = true,
                Some(_) => saw_other = true,
            }
        }
        let kinds = usize::from(saw_f64)
            + usize::from(saw_bool)
            + usize::from(saw_str)
            + usize::from(saw_other);
        let data = if kinds == 0 {
            ColumnData::Nulls
        } else if !saw_other && kinds == 1 && saw_f64 {
            let mut values = Vec::with_capacity(n);
            let mut valid = Vec::with_capacity(n);
            for row in rows {
                if let Some(HostValue::Num(v)) = row.get(name) {
                    values.push(*v);
                    valid.push(true);
                } else {
                    values.push(0.0);
                    valid.push(false);
                }
            }
            ColumnData::F64 {
                values,
                valid: any_null.then_some(valid),
            }
        } else if !saw_other && kinds == 1 && saw_bool {
            let mut values = Vec::with_capacity(n);
            let mut valid = Vec::with_capacity(n);
            for row in rows {
                if let Some(HostValue::Bool(b)) = row.get(name) {
                    values.push(*b);
                    valid.push(true);
                } else {
                    values.push(false);
                    valid.push(false);
                }
            }
            ColumnData::Bool {
                values,
                valid: any_null.then_some(valid),
            }
        } else if !saw_other && kinds == 1 && saw_str {
            let mut values = Vec::with_capacity(n);
            let mut valid = Vec::with_capacity(n);
            for row in rows {
                if let Some(HostValue::Str(s)) = row.get(name) {
                    values.push(s.clone());
                    valid.push(true);
                } else {
                    values.push(String::new());
                    valid.push(false);
                }
            }
            ColumnData::Str {
                values,
                valid: any_null.then_some(valid),
            }
        } else {
            let values = rows
                .iter()
                .map(|r| r.get(name).cloned().unwrap_or(HostValue::Null))
                .collect();
            ColumnData::Any(values)
        };
        columns.push(Column {
            name: name.to_owned(),
            data,
        });
    }
    Table {
        row_count: n,
        columns,
    }
}

pub(super) fn collect_times_from_host(value: &HostValue, out: &mut Vec<i128>) {
    match value {
        HostValue::Int(ns) if *ns > 1_000_000_000_000_000_000 => out.push(*ns),
        HostValue::Str(s)
            if (18..=20).contains(&s.len())
                && s.bytes().all(|b| b.is_ascii_digit())
                && let Ok(ns) = s.parse::<i128>() =>
        {
            out.push(ns);
        }
        HostValue::List(items) => {
            for item in items {
                collect_times_from_host(item, out);
            }
        }
        HostValue::Record(members) => {
            for (_, v) in members {
                collect_times_from_host(v, out);
            }
        }
        HostValue::Table(table) => {
            for col in &table.columns {
                match &col.data {
                    ColumnData::I128 { values, valid } => {
                        for (i, &ns) in values.iter().enumerate() {
                            if valid
                                .as_ref()
                                .is_none_or(|v| v.get(i).copied().unwrap_or(false))
                                && ns > 1_000_000_000_000_000_000
                            {
                                out.push(ns);
                            }
                        }
                    }
                    ColumnData::Str { values, valid } => {
                        for (i, s) in values.iter().enumerate() {
                            if valid
                                .as_ref()
                                .is_none_or(|v| v.get(i).copied().unwrap_or(false))
                                && (18..=20).contains(&s.len())
                                && s.bytes().all(|b| b.is_ascii_digit())
                                && let Ok(ns) = s.parse::<i128>()
                            {
                                out.push(ns);
                            }
                        }
                    }
                    ColumnData::Any(values) => {
                        for v in values {
                            collect_times_from_host(v, out);
                        }
                    }
                    ColumnData::Nulls | ColumnData::F64 { .. } | ColumnData::Bool { .. } => {}
                }
            }
        }
        _ => {}
    }
}

pub(super) fn range_record(
    from_ns: Option<&str>,
    to_ns: Option<&str>,
    resolution: Option<&str>,
    truncated: bool,
) -> HostValue {
    let mut fields = Vec::with_capacity(4);
    if let Some(s) = from_ns {
        fields.push(("fromNs".to_owned(), HostValue::Str(s.to_owned())));
    }
    if let Some(s) = to_ns {
        fields.push(("toNs".to_owned(), HostValue::Str(s.to_owned())));
    }
    if let Some(s) = resolution {
        fields.push(("resolution".to_owned(), HostValue::Str(s.to_owned())));
    }
    fields.push(("truncated".to_owned(), HostValue::Bool(truncated)));
    HostValue::Record(fields)
}

pub(super) fn units_record(units: &BTreeMap<String, String>) -> HostValue {
    HostValue::Record(
        units
            .iter()
            .map(|(k, v)| (k.clone(), HostValue::Str(v.clone())))
            .collect(),
    )
}

/// Converts raw SQL [`RowsData`] into a columnar [`Table`] for custom `.wasm` plugins.
#[expect(
    clippy::too_many_lines,
    reason = "maps all five columnar wire types with validity bitmaps"
)]
#[must_use]
pub fn rows_to_columnar(result: &RowsData) -> (Table, Vec<i128>) {
    let n = result.rows.len();
    let mut times = Vec::new();
    let mut columns = Vec::with_capacity(result.columns.len());
    for (col_idx, col) in result.columns.iter().enumerate() {
        let data = match col.col_type.as_str() {
            "timestamp" => {
                let mut values = Vec::with_capacity(n);
                let mut valid = Vec::with_capacity(n);
                let mut any_null = false;
                for row in &result.rows {
                    let cell = row.get(col_idx);
                    let parsed = cell.and_then(|c| match c {
                        serde_json::Value::String(s) if s.len() <= 20 && is_int_str(s) => {
                            s.parse::<i128>().ok()
                        }
                        serde_json::Value::Number(num) => num.as_i64().map(i128::from),
                        _ => None,
                    });
                    if let Some(ns) = parsed {
                        values.push(ns);
                        valid.push(true);
                        times.push(ns);
                    } else {
                        values.push(0);
                        valid.push(false);
                        any_null = true;
                    }
                }
                ColumnData::I128 {
                    values,
                    valid: any_null.then_some(valid),
                }
            }
            "int" | "float" | "number" | "duration" | "integer" | "double" | "u64" | "i64"
            | "f64" => {
                let mut values = Vec::with_capacity(n);
                let mut valid = Vec::with_capacity(n);
                let mut any_null = false;
                for row in &result.rows {
                    let parsed = row
                        .get(col_idx)
                        .filter(|v| !v.is_null())
                        .and_then(|v| parse_number(v, "number").ok());
                    if let Some(v) = parsed {
                        values.push(v);
                        valid.push(true);
                    } else {
                        values.push(0.0);
                        valid.push(false);
                        any_null = true;
                    }
                }
                ColumnData::F64 {
                    values,
                    valid: any_null.then_some(valid),
                }
            }
            "bool" | "boolean" => {
                let mut values = Vec::with_capacity(n);
                let mut valid = Vec::with_capacity(n);
                let mut any_null = false;
                for row in &result.rows {
                    if let Some(b) = row.get(col_idx).and_then(serde_json::Value::as_bool) {
                        values.push(b);
                        valid.push(true);
                    } else {
                        values.push(false);
                        valid.push(false);
                        any_null = true;
                    }
                }
                ColumnData::Bool {
                    values,
                    valid: any_null.then_some(valid),
                }
            }
            "string" => {
                let mut values = Vec::with_capacity(n);
                let mut valid = Vec::with_capacity(n);
                let mut any_null = false;
                for row in &result.rows {
                    if let Some(s) = row.get(col_idx).and_then(serde_json::Value::as_str) {
                        values.push(s.to_owned());
                        valid.push(true);
                    } else {
                        values.push(String::new());
                        valid.push(false);
                        any_null = true;
                    }
                }
                ColumnData::Str {
                    values,
                    valid: any_null.then_some(valid),
                }
            }
            _ => {
                let values = result
                    .rows
                    .iter()
                    .map(|row| row.get(col_idx).map_or(HostValue::Null, flat_cell))
                    .collect();
                ColumnData::Any(values)
            }
        };
        columns.push(Column {
            name: col.name.clone(),
            data,
        });
    }
    (
        Table {
            row_count: n,
            columns,
        },
        times,
    )
}

/// Builds the custom-plugin [`HostValue`] input (`{ rows, range }` or `{ frames, unit, range }`).
#[must_use]
pub fn prepare_custom_input(result: &DataResult) -> (HostValue, usize, Vec<i128>) {
    match result {
        DataResult::Rows(rows) => {
            let (table, times) = rows_to_columnar(rows);
            let count = rows.rows.len();
            let input = HostValue::Record(vec![
                ("rows".to_owned(), HostValue::Table(table)),
                (
                    "range".to_owned(),
                    range_record(
                        rows.from_ns.as_deref(),
                        rows.to_ns.as_deref(),
                        rows.resolution.as_deref(),
                        rows.truncated,
                    ),
                ),
            ]);
            (input, count, times)
        }
        DataResult::Tree(tree) => {
            let table = tree_to_columnar(tree);
            let count = tree.frames.len();
            let input = HostValue::Record(vec![
                ("frames".to_owned(), HostValue::Table(table)),
                ("unit".to_owned(), HostValue::Str(tree.unit.clone())),
                (
                    "range".to_owned(),
                    range_record(
                        tree.from_ns.as_deref(),
                        tree.to_ns.as_deref(),
                        tree.resolution.as_deref(),
                        tree.truncated,
                    ),
                ),
            ]);
            (input, count, Vec::new())
        }
    }
}
