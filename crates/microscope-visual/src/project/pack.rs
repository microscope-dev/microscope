//! Columnar row packing, waterfall span nesting, and custom-plugin table input builders.

use std::collections::BTreeMap;

use super::{DataResult, RowsData};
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

pub(super) fn host_time_difference(value: &HostValue, origin: &HostValue) -> Result<f64, Error> {
    match (value, origin) {
        (HostValue::Str(a), HostValue::Str(b)) => {
            if let (Ok(ai), Ok(bi)) = (a.parse::<i128>(), b.parse::<i128>())
                && is_int_str(a)
                && is_int_str(b)
            {
                let diff = ai.checked_sub(bi).ok_or_else(|| {
                    Error::Invalid("timestamp difference overflows i128".to_owned())
                })?;
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "relative offset after i128 epoch subtraction fits chart f64 precision"
                )]
                return Ok(diff as f64);
            }
            let af = host_to_number(value, "time")?;
            let bf = host_to_number(origin, "time")?;
            Ok(af - bf)
        }
        (HostValue::Int(a), HostValue::Int(b)) => {
            let diff = a
                .checked_sub(*b)
                .ok_or_else(|| Error::Invalid("timestamp difference overflows i128".to_owned()))?;
            #[expect(
                clippy::cast_precision_loss,
                reason = "relative offset after i128 epoch subtraction fits chart f64 precision"
            )]
            Ok(diff as f64)
        }
        _ => Ok(host_to_number(value, "time")? - host_to_number(origin, "time")?),
    }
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

pub(super) fn is_valid_trace_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()) && !s.bytes().all(|b| b == b'0')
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
    let mut stack: Vec<(usize, usize)> = roots.iter().rev().map(|&i| (i, 0)).collect();
    while let Some((idx, depth)) = stack.pop() {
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
