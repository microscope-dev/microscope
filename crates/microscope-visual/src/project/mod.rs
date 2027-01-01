//! Unified dashboard table and time-series projections for all 18 built-in
//! marks, shared between native CLI/terminal and browser `visual-host.wasm`.

mod fit;
mod pack;

use std::collections::BTreeMap;

use crate::decimate::decimate;
use crate::tree::tree_slice;
use crate::{Column, ColumnData, Error, HostValue, Table};

pub use fit::{
    ColumnSpec, DataResult, FitProblem, FitResult, MAX_MARKS, ProjectedSlice, Projection,
    ROW_HEIGHT, RowsData, fit,
};
pub use pack::{
    CounterSample, HistogramBucket, explicit_histogram_buckets, exponential_histogram_buckets,
    filter_rows_by_interval, format_bucket_label, histogram_buckets_to_rows,
    normalize_counter_series, parse_timestamp_i128, prepare_custom_input, rows_to_columnar,
};

use crate::selection::{is_valid_trace_id, sanitize_display_text};
use fit::bind;
use pack::{
    ProjectedRow, collect_times_from_host, flat_cell, host_as_string, host_time_difference,
    host_to_number, nest_waterfall, pack_rows_table, parse_number, range_record, spacing,
    time_difference, units_record, window_rows,
};
/// Projects `result` for a built-in `mark`, returning a columnar `HostValue::Table`
/// input record ready for `encode_value` and `views/visualizers-wasm`.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "single authoritative projection entry point for all 18 marks"
)]
pub fn project(
    mark: Projection,
    fields: &BTreeMap<String, String>,
    result: &DataResult,
    width: f64,
    offset: f64,
    height: f64,
    focus: Option<&str>,
    options: &BTreeMap<String, HostValue>,
) -> Result<ProjectedSlice, Error> {
    if !width.is_finite()
        || width <= 0.0
        || !height.is_finite()
        || height <= 0.0
        || !offset.is_finite()
        || width > 32_768.0
        || height > 32_768.0
    {
        return Err(Error::Invalid(format!(
            "{}: invalid viewport",
            mark.as_str()
        )));
    }
    let offset = offset.max(0.0);

    let options_val = HostValue::Record(
        options
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
    );

    if let Some(profile_mark) = mark.as_profile_mark() {
        let DataResult::Tree(tree) = result else {
            return Err(Error::Invalid(format!(
                "{}: requires a profile tree without field mappings",
                mark.as_str()
            )));
        };
        if !fields.is_empty() {
            return Err(Error::Invalid(format!(
                "{}: requires a profile tree without field mappings",
                mark.as_str()
            )));
        }
        let slice = tree_slice(profile_mark, tree, width, offset, height, focus)?;
        let visible_rows = slice.rows.row_count;
        let mut units = BTreeMap::new();
        units.insert("value".to_owned(), slice.unit);
        let mut members = vec![
            ("rows".to_owned(), HostValue::Table(slice.rows)),
            ("profile".to_owned(), slice.profile.to_host_value()),
            ("units".to_owned(), units_record(&units)),
            ("top".to_owned(), HostValue::Num(slice.top)),
            ("step".to_owned(), HostValue::Num(slice.step)),
            (
                "rowCount".to_owned(),
                #[expect(clippy::cast_precision_loss, reason = "frame count fits in f64")]
                HostValue::Num(tree.frames.len() as f64),
            ),
            ("height".to_owned(), HostValue::Num(height)),
            (
                "projection".to_owned(),
                HostValue::Str(mark.as_str().to_owned()),
            ),
            ("options".to_owned(), options_val),
            (
                "range".to_owned(),
                range_record(
                    tree.from_ns.as_deref(),
                    tree.to_ns.as_deref(),
                    tree.resolution.as_deref(),
                    tree.truncated,
                ),
            ),
        ];
        if let Some(peak_delta) = slice.peak_delta {
            members.push(("peakDelta".to_owned(), HostValue::Num(peak_delta)));
        }
        return Ok(ProjectedSlice {
            indices: slice.indices,
            input: HostValue::Record(members),
            total_height: slice.total,
            row_count: visible_rows,
            times_ns: Vec::new(),
        });
    }

    let DataResult::Rows(data) = result else {
        return Err(Error::Invalid(format!(
            "{}: requires SQL rows",
            mark.as_str()
        )));
    };
    let requested = mark.roles().unwrap_or(&[]);
    let (bindings, units) = bind(mark, requested, fields, &data.columns)?;
    let step = ROW_HEIGHT;
    let scroll = mark.scroll_step() != 0.0;
    let header = if mark == Projection::Table && !data.rows.is_empty() {
        step
    } else {
        0.0
    };
    #[expect(clippy::cast_precision_loss, reason = "row count fits in f64")]
    let total = if scroll {
        (data.rows.len() as f64).mul_add(step, header)
    } else {
        height
    };
    let first_f = if scroll {
        ((offset - header) / step).floor().max(0.0)
    } else {
        0.0
    };
    let end_f = if scroll {
        ((offset + height - header) / step).ceil().max(0.0)
    } else {
        #[expect(clippy::cast_precision_loss, reason = "row count fits in f64")]
        {
            data.rows.len() as f64
        }
    };
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped non-negative scroll row indices"
    )]
    let (first, end) = (
        (first_f as usize).min(data.rows.len()),
        (end_f as usize).min(data.rows.len()),
    );
    let top = if scroll {
        header + first_f * step - offset
    } else {
        0.0
    };

    let range = range_record(
        data.from_ns.as_deref(),
        data.to_ns.as_deref(),
        data.resolution.as_deref(),
        data.truncated,
    );

    let finish = |indices: Vec<usize>,
                  rows_table: Table,
                  extra: Vec<(String, HostValue)>|
     -> ProjectedSlice {
        let visible_rows = rows_table.row_count;
        let mut members = Vec::with_capacity(9 + extra.len());
        members.push(("rows".to_owned(), HostValue::Table(rows_table)));
        members.push(("units".to_owned(), units_record(&units)));
        members.push(("top".to_owned(), HostValue::Num(top)));
        members.push(("step".to_owned(), HostValue::Num(step)));
        members.push((
            "rowCount".to_owned(),
            #[expect(clippy::cast_precision_loss, reason = "row count fits in f64")]
            HostValue::Num(data.rows.len() as f64),
        ));
        members.push(("height".to_owned(), HostValue::Num(height)));
        members.push((
            "projection".to_owned(),
            HostValue::Str(mark.as_str().to_owned()),
        ));
        members.push(("options".to_owned(), options_val));
        members.push(("range".to_owned(), range));
        members.extend(extra);
        let input = HostValue::Record(members);
        let mut times_ns = Vec::new();
        collect_times_from_host(&input, &mut times_ns);
        ProjectedSlice {
            indices: indices
                .into_iter()
                .map(|i| isize::try_from(i).unwrap_or(-1))
                .collect(),
            input,
            total_height: total,
            row_count: visible_rows,
            times_ns,
        }
    };

    if matches!(
        mark,
        Projection::Logs | Projection::Table | Projection::Traces
    ) {
        let indices: Vec<usize> = (first..end).collect();
        if mark == Projection::Table {
            let cells: Vec<HostValue> = indices
                .iter()
                .map(|&i| {
                    let row = data.rows.get(i).map_or(&[][..], Vec::as_slice);
                    HostValue::List(row.iter().map(flat_cell).collect())
                })
                .collect();
            let table = Table {
                row_count: indices.len(),
                columns: vec![Column {
                    name: "cells".to_owned(),
                    data: ColumnData::Any(cells),
                }],
            };
            let columns_val = HostValue::List(
                data.columns
                    .iter()
                    .map(|c| HostValue::Str(c.name.clone()))
                    .collect(),
            );
            let types_val = HostValue::List(
                data.columns
                    .iter()
                    .map(|c| HostValue::Str(c.col_type.clone()))
                    .collect(),
            );
            return Ok(finish(
                indices,
                table,
                vec![
                    ("columns".to_owned(), columns_val),
                    ("types".to_owned(), types_val),
                ],
            ));
        }

        let mut rows = window_rows(data, &indices, &bindings)?;
        let mut extra = Vec::new();
        let table = if mark == Projection::Logs {
            for row in &mut rows {
                for key in ["message", "severity", "service"] {
                    if let Some(HostValue::Str(s)) = row.get_mut(key) {
                        *s = sanitize_display_text(s);
                    }
                }
                let trace_str = row
                    .remove("trace")
                    .as_ref()
                    .map_or_else(String::new, host_as_string);
                let link = if is_valid_trace_id(&trace_str) {
                    HostValue::Str(trace_str[trace_str.len() - 6..].to_owned())
                } else {
                    HostValue::Null
                };
                row.insert("link".to_owned(), link);
            }
            pack_rows_table(&rows, &["time", "severity", "message", "service", "link"])
        } else {
            if let Some(&dur_col) = bindings.get("duration") {
                let mut peak = 0.0_f64;
                for row in &data.rows {
                    let val = row
                        .get(dur_col)
                        .filter(|v| !v.is_null())
                        .map_or(Ok(0.0), |v| parse_number(v, "duration"))?;
                    if val > peak {
                        peak = val;
                    }
                }
                extra.push(("peak".to_owned(), HostValue::Num(peak)));
            }
            pack_rows_table(&rows, &["time", "trace", "duration", "service", "label"])
        };
        return Ok(finish(indices, table, extra));
    }

    if mark == Projection::Stat {
        if data.rows.len() > 1 {
            return Err(Error::Invalid("stat: aggregate to one row".to_owned()));
        }
        let &col = bindings
            .get("value")
            .ok_or_else(|| Error::Invalid("Missing stat field".to_owned()))?;
        let indices = if data.rows.is_empty() {
            Vec::new()
        } else {
            vec![0]
        };
        let rows = window_rows(data, &indices, &bindings)?;
        let table = pack_rows_table(&rows, &["value"]);
        let exact = data
            .rows
            .first()
            .and_then(|r| r.get(col))
            .map_or(HostValue::Null, flat_cell);
        let mut extra = vec![("exact".to_owned(), exact)];
        if let Some(c) = data.columns.get(col) {
            extra.push(("valueLabel".to_owned(), HostValue::Str(c.name.clone())));
        }
        return Ok(finish(indices, table, extra));
    }

    if mark == Projection::Line {
        let &time_col = bindings
            .get("time")
            .ok_or_else(|| Error::Invalid("Missing line fields".to_owned()))?;
        let &val_col = bindings
            .get("value")
            .ok_or_else(|| Error::Invalid("Missing line fields".to_owned()))?;
        let origin = data
            .rows
            .first()
            .and_then(|r| r.get(time_col))
            .unwrap_or(&serde_json::Value::Null);
        let row_len = data.rows.len();
        let mut xs = Vec::with_capacity(row_len);
        let mut ys = Vec::with_capacity(row_len);
        let mut sorted = true;
        for (idx, row) in data.rows.iter().enumerate() {
            let time_cell = row.get(time_col).unwrap_or(&serde_json::Value::Null);
            let x_val = time_difference(time_cell, origin)?;
            if idx > 0 && x_val < xs[idx - 1] {
                sorted = false;
            }
            let val_cell = row.get(val_col).unwrap_or(&serde_json::Value::Null);
            let y_val = if val_cell.is_null() {
                f64::NAN
            } else {
                parse_number(val_cell, "value")?
            };
            xs.push(x_val);
            ys.push(y_val);
        }
        let (order, xs, ys) = if sorted {
            (None, xs, ys)
        } else {
            let mut order: Vec<usize> = (0..row_len).collect();
            order.sort_by(|&a, &b| xs[a].total_cmp(&xs[b]));
            let min = order.first().map_or(0.0, |&i| xs[i]);
            let ordered_x: Vec<f64> = order.iter().map(|&i| xs[i] - min).collect();
            let ordered_y: Vec<f64> = order.iter().map(|&i| ys[i]).collect();
            (Some(order), ordered_x, ordered_y)
        };
        let stride = spacing(&xs);
        let extent = xs.last().copied().unwrap_or(0.0);
        let x1 = if extent == 0.0 { 1.0 } else { extent };
        let points = decimate(&xs, &ys, 0.0, x1, width);
        if points.indices.len() > MAX_MARKS {
            return Err(Error::Invalid(
                "line: too many marks; narrow the range or group the query".to_owned(),
            ));
        }
        let indices: Vec<usize> = points
            .indices
            .iter()
            .map(|&idx| order.as_ref().map_or(idx, |o| o[idx]))
            .collect();
        let mut rows = window_rows(data, &indices, &bindings)?;
        for (row, &kept_idx) in rows.iter_mut().zip(&points.indices) {
            row.insert("x".to_owned(), HostValue::Num(xs[kept_idx]));
        }
        let table = pack_rows_table(&rows, &["time", "value", "x"]);
        return Ok(finish(
            indices,
            table,
            vec![
                ("extent".to_owned(), HostValue::Num(extent)),
                ("stride".to_owned(), HostValue::Num(stride)),
            ],
        ));
    }

    // Remaining marks: bars, latency, histogram, heatmap, ranked, breakdown, timeline, waterfall.
    let all_indices: Vec<usize> = (0..data.rows.len()).collect();
    let mut rows = window_rows(data, &all_indices, &bindings)?;
    let mut order = all_indices;
    let mut extent = 0.0_f64;
    let mut summary: Option<(f64, f64, f64)> = None;

    if bindings.contains_key("time") {
        let origin = rows
            .first()
            .and_then(|r| r.get("time"))
            .cloned()
            .unwrap_or(HostValue::Null);
        let mut min_x = 0.0_f64;
        for row in &mut rows {
            let t = row.get("time").unwrap_or(&HostValue::Null);
            let x = host_time_difference(t, &origin)?;
            if x < min_x {
                min_x = x;
            }
            row.insert("x".to_owned(), HostValue::Num(x));
        }
        for row in &mut rows {
            let x = match row.get("x") {
                Some(&HostValue::Num(v)) => v - min_x,
                _ => 0.0,
            };
            row.insert("x".to_owned(), HostValue::Num(x));
            let dur = if scroll {
                row.get("duration")
                    .map_or(Ok(0.0), |v| host_to_number(v, "duration"))?
            } else {
                0.0
            };
            if x + dur > extent {
                extent = x + dur;
            }
        }
        if scroll
            && let (Some(du), Some(tu)) = (units.get("duration"), units.get("time"))
            && !du.is_empty()
            && !tu.is_empty()
            && du != tu
        {
            return Err(Error::Invalid(format!(
                "{}: duration and time need matching units",
                mark.as_str()
            )));
        }
        if mark == Projection::Waterfall && bindings.contains_key("span") {
            order = nest_waterfall(&mut rows)?;
        }
        if !scroll || mark == Projection::Timeline {
            order.sort_by(|&a, &b| {
                let xa = match rows[a].get("x") {
                    Some(&HostValue::Num(v)) => v,
                    _ => 0.0,
                };
                let xb = match rows[b].get("x") {
                    Some(&HostValue::Num(v)) => v,
                    _ => 0.0,
                };
                xa.total_cmp(&xb)
            });
        }
    } else if scroll {
        order.sort_by(|&a, &b| {
            let va = match rows[a].get("value") {
                Some(&HostValue::Num(v)) => v,
                _ => f64::NEG_INFINITY,
            };
            let vb = match rows[b].get("value") {
                Some(&HostValue::Num(v)) => v,
                _ => f64::NEG_INFINITY,
            };
            vb.total_cmp(&va)
        });
        let mut minimum = 0.0_f64;
        let mut maximum = 0.0_f64;
        let mut sum = 0.0_f64;
        for row in &rows {
            let v = match row.get("value") {
                Some(&HostValue::Num(v)) => v,
                _ => 0.0,
            };
            if mark == Projection::Breakdown && v < 0.0 {
                return Err(Error::Invalid(
                    "breakdown: shares require non-negative values; use Ranked for signed values"
                        .to_owned(),
                ));
            }
            if v < minimum {
                minimum = v;
            }
            if v > maximum {
                maximum = v;
            }
            sum += v;
        }
        extent = (-minimum).max(maximum);
        summary = Some((minimum, maximum, sum));
    } else if mark == Projection::Histogram {
        order.sort_by(|&a, &b| {
            let ba = match rows[a].get("bucket") {
                Some(&HostValue::Num(v)) => v,
                _ => 0.0,
            };
            let bb = match rows[b].get("bucket") {
                Some(&HostValue::Num(v)) => v,
                _ => 0.0,
            };
            ba.total_cmp(&bb)
        });
    }

    let indices: Vec<usize> = if scroll {
        order[first.min(order.len())..end.min(order.len())].to_vec()
    } else {
        order
    };
    if indices.len() > MAX_MARKS {
        return Err(Error::Invalid(format!(
            "{}: too many marks; narrow the range or group the query",
            mark.as_str()
        )));
    }
    let visible: Vec<ProjectedRow> = indices
        .iter()
        .map(|&i| {
            if mark == Projection::Waterfall {
                let mut stripped = BTreeMap::new();
                for key in [
                    "time", "duration", "label", "x", "depth", "orphan", "service", "status",
                ] {
                    if let Some(v) = rows[i].get(key) {
                        stripped.insert(key.to_owned(), v.clone());
                    }
                }
                stripped
            } else {
                rows[i].clone()
            }
        })
        .collect();

    let col_names: &[&str] = match mark {
        Projection::Bars | Projection::Latency => &["time", "value", "x"],
        Projection::Histogram => &["bucket", "count"],
        Projection::Heatmap => &["time", "bucket", "count", "x"],
        Projection::Ranked | Projection::Breakdown => &["label", "value"],
        Projection::Timeline => &["time", "duration", "label", "x", "service", "status"],
        Projection::Waterfall => &[
            "time", "duration", "label", "x", "depth", "orphan", "service", "status",
        ],
        _ => &[],
    };
    let table = pack_rows_table(&visible, col_names);
    let mut extra = vec![
        ("extent".to_owned(), HostValue::Num(extent)),
        (
            "first".to_owned(),
            #[expect(
                clippy::cast_precision_loss,
                reason = "scroll offset index fits in f64"
            )]
            HostValue::Num(first as f64),
        ),
    ];
    if let Some((minimum, maximum, sum)) = summary {
        extra.push(("minimum".to_owned(), HostValue::Num(minimum)));
        extra.push(("maximum".to_owned(), HostValue::Num(maximum)));
        extra.push(("sum".to_owned(), HostValue::Num(sum)));
    }
    Ok(finish(indices, table, extra))
}
