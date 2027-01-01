//! Browser host WebAssembly bridge for `microscope-visual`.
//!
//! Exposes profile/table/time-series projections, column fitting, spike-preserving
//! decimation, and `microscope_visual_v1` binary input encoding so the web UI
//! shares the exact Rust implementation without duplicating logic in TypeScript.

#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used,
    )
)]

#[cfg(target_arch = "wasm32")]
mod exports;

use std::collections::BTreeMap;

use microscope_visual::{
    ArrayKind, Column, ColumnData, ColumnSpec, DataResult, HostValue, Projection, Table, decimate,
    encode_value, fit, prepare_custom_input, project,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ok = 0,
    Invalid = 1,
}

#[derive(Debug, Default)]
pub struct Response {
    pub json: Vec<u8>,
    pub binary: Vec<u8>,
}

#[derive(Deserialize)]
struct FitRequest {
    mark: String,
    #[serde(default)]
    fields: BTreeMap<String, String>,
    columns: Vec<ColumnSpec>,
}

#[derive(Deserialize)]
struct PrepareRequest {
    mark: String,
    #[serde(default)]
    fields: BTreeMap<String, String>,
    #[serde(default)]
    result: Option<DataResult>,
    #[serde(default, rename = "resultId")]
    result_id: Option<u32>,
    width: f64,
    offset: f64,
    height: f64,
    #[serde(default, rename = "viewportHeight")]
    viewport_height: Option<f64>,
    #[serde(default)]
    focus: Option<String>,
    #[serde(default)]
    options: BTreeMap<String, Value>,
    #[serde(default)]
    custom: bool,
}

#[derive(Serialize)]
struct ProfileSummaryRow {
    name: String,
    #[serde(rename = "self")]
    self_weight: f64,
    inclusive: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    baseline: Option<f64>,
}

#[derive(Serialize)]
struct PrepareResponse {
    indices: Vec<isize>,
    height: f64,
    #[serde(rename = "rowCount")]
    row_count: usize,
    times: Vec<String>,
    #[serde(rename = "profileRows", skip_serializing_if = "Option::is_none")]
    profile_rows: Option<Vec<ProfileSummaryRow>>,
}

/// Evaluates column-role fitting for one built-in projection.
pub fn handle_fit(input: &[u8]) -> Result<Response, String> {
    let req: FitRequest = serde_json::from_slice(input).map_err(|e| e.to_string())?;
    let mark =
        Projection::parse(&req.mark).ok_or_else(|| format!("unknown projection `{}`", req.mark))?;
    let out = fit(mark, &req.fields, &req.columns);
    let json = serde_json::to_vec(&out).map_err(|e| e.to_string())?;
    Ok(Response {
        json,
        binary: Vec::new(),
    })
}

/// Parses a [`DataResult`] JSON payload for caching across scroll/zoom calls.
pub fn parse_result(input: &[u8]) -> Result<DataResult, String> {
    serde_json::from_slice(input).map_err(|e| e.to_string())
}

/// Projects a SQL-row or profile-tree result and encodes its columnar `HostValue`
/// directly to `microscope_visual_v1` binary bytes.
pub fn handle_prepare<'a>(
    input: &[u8],
    lookup: impl FnOnce(u32) -> Option<&'a DataResult>,
) -> Result<Response, String> {
    let req: PrepareRequest = serde_json::from_slice(input).map_err(|e| e.to_string())?;
    let inline = req.result;
    let result: &DataResult = match (&inline, req.result_id) {
        (Some(r), _) => r,
        (None, Some(id)) => lookup(id).ok_or_else(|| format!("cached result {id} not found"))?,
        (None, None) => return Err("prepare request missing result or resultId".to_owned()),
    };
    if req.custom {
        let (host_input, row_count, times) = prepare_custom_input(result);
        let binary = encode_value(&host_input);
        let resp = PrepareResponse {
            indices: (0..row_count)
                .map(|i| isize::try_from(i).unwrap_or(-1))
                .collect(),
            height: req.height,
            row_count,
            times: times.into_iter().map(|t| t.to_string()).collect(),
            profile_rows: None,
        };
        let json = serde_json::to_vec(&resp).map_err(|e| e.to_string())?;
        return Ok(Response { json, binary });
    }

    let mark =
        Projection::parse(&req.mark).ok_or_else(|| format!("{}: visualizer missing", req.mark))?;
    let mut options = BTreeMap::new();
    for (k, v) in req.options {
        options.insert(k, json_option_to_host(&v));
    }
    let mut slice = project(
        mark,
        &req.fields,
        result,
        req.width,
        req.offset,
        req.height,
        req.focus.as_deref(),
        &options,
    )
    .map_err(|e| e.to_string())?;

    if let Some(vp_h) = req.viewport_height
        && let HostValue::Record(ref mut members) = slice.input
        && let Some((_, HostValue::Num(draw_h))) = members.iter_mut().find(|(k, _)| k == "height")
    {
        *draw_h = vp_h.max((*draw_h).min(slice.total_height - req.offset.max(0.0)));
    }

    let profile_rows = if matches!(mark, Projection::Functions | Projection::Comparison) {
        extract_profile_summary(&slice.input)
    } else {
        None
    };

    let binary = encode_value(&slice.input);
    let resp = PrepareResponse {
        indices: slice.indices,
        height: slice.total_height,
        row_count: slice.row_count,
        times: slice.times_ns.into_iter().map(|t| t.to_string()).collect(),
        profile_rows,
    };
    let json = serde_json::to_vec(&resp).map_err(|e| e.to_string())?;
    Ok(Response { json, binary })
}

/// Runs spike-preserving min-max decimation on raw binary little-endian `(x0, x1, columns, n, xs[n], ys[n])`
/// so IEEE-754 floats (including `NaN` gaps and subnormals) round-trip bit-identically.
pub fn handle_decimate(input: &[u8]) -> Result<Response, String> {
    if input.len() < 28 {
        return Err("decimate binary header truncated".to_owned());
    }
    let read_f64 = |off: usize| -> f64 {
        let mut buf = [0_u8; 8];
        buf.copy_from_slice(&input[off..off + 8]);
        f64::from_le_bytes(buf)
    };
    let x0 = read_f64(0);
    let x1 = read_f64(8);
    let columns = read_f64(16);
    let n = u32::from_le_bytes([input[24], input[25], input[26], input[27]]) as usize;
    let expected = 28_usize
        .checked_add(n.checked_mul(16).ok_or("decimate length overflow")?)
        .ok_or("decimate length overflow")?;
    if input.len() != expected {
        return Err(format!(
            "decimate payload is {} bytes, expected {expected}",
            input.len()
        ));
    }
    let mut xs = Vec::with_capacity(n);
    let mut ys = Vec::with_capacity(n);
    let xs_off = 28;
    let ys_off = 28 + n * 8;
    for i in 0..n {
        xs.push(read_f64(xs_off + i * 8));
        ys.push(read_f64(ys_off + i * 8));
    }
    let dec = decimate(&xs, &ys, x0, x1, columns);
    let out_n = dec.indices.len();
    let mut binary = Vec::with_capacity(5 + out_n * 20);
    binary.push(u8::from(dec.merged));
    let out_n_u32 = u32::try_from(out_n).unwrap_or(u32::MAX);
    binary.extend_from_slice(&out_n_u32.to_le_bytes());
    for &x in &dec.xs {
        binary.extend_from_slice(&x.to_le_bytes());
    }
    for &y in &dec.ys {
        binary.extend_from_slice(&y.to_le_bytes());
    }
    for &idx in &dec.indices {
        binary.extend_from_slice(&u32::try_from(idx).unwrap_or(u32::MAX).to_le_bytes());
    }
    Ok(Response {
        json: Vec::new(),
        binary,
    })
}

/// Encodes a JSON-described host message plus optional sidecar binary tail
/// (for `TypedArray` and pre-encoded `RawVisualValue` payloads) into
/// `microscope_visual_v1` binary bytes.
pub fn handle_encode_value(json_bytes: &[u8], tail: &[u8]) -> Result<Response, String> {
    let val: Value = serde_json::from_slice(json_bytes).map_err(|e| e.to_string())?;
    let mut binary = Vec::with_capacity(json_bytes.len() + tail.len());
    encode_tagged(&val, tail, &mut binary)?;
    Ok(Response {
        json: Vec::new(),
        binary,
    })
}

fn extract_profile_summary(input: &HostValue) -> Option<Vec<ProfileSummaryRow>> {
    let HostValue::Record(members) = input else {
        return None;
    };
    let table = members.iter().find_map(|(k, v)| match (k.as_str(), v) {
        ("rows", HostValue::Table(t)) => Some(t),
        _ => None,
    })?;
    let names = table
        .columns
        .iter()
        .find_map(|c| match (&c.name[..], &c.data) {
            ("name", ColumnData::Str { values, .. }) => Some(values.as_slice()),
            _ => None,
        })?;
    let selfs = table
        .columns
        .iter()
        .find_map(|c| match (&c.name[..], &c.data) {
            ("self", ColumnData::F64 { values, .. }) => Some(values.as_slice()),
            _ => None,
        })?;
    let inclusives = table
        .columns
        .iter()
        .find_map(|c| match (&c.name[..], &c.data) {
            ("inclusive", ColumnData::F64 { values, .. }) => Some(values.as_slice()),
            _ => None,
        })?;
    let baselines = table
        .columns
        .iter()
        .find_map(|c| match (&c.name[..], &c.data) {
            ("baseline", ColumnData::F64 { values, .. }) => Some(values.as_slice()),
            _ => None,
        });
    let mut rows = Vec::with_capacity(table.row_count);
    for i in 0..table.row_count {
        rows.push(ProfileSummaryRow {
            name: names.get(i).cloned().unwrap_or_default(),
            self_weight: selfs.get(i).copied().unwrap_or(0.0),
            inclusive: inclusives.get(i).copied().unwrap_or(0.0),
            baseline: baselines.and_then(|b| b.get(i).copied()),
        });
    }
    Some(rows)
}

fn json_option_to_host(v: &Value) -> HostValue {
    match v {
        Value::Null => HostValue::Null,
        Value::Bool(b) => HostValue::Bool(*b),
        Value::Number(n) => HostValue::Num(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => HostValue::Str(s.clone()),
        Value::Array(items) => HostValue::List(items.iter().map(json_option_to_host).collect()),
        Value::Object(map) => HostValue::Record(
            map.iter()
                .map(|(k, val)| (k.clone(), json_option_to_host(val)))
                .collect(),
        ),
    }
}

fn slice_tail<'a>(
    tail: &'a [u8],
    obj: &serde_json::Map<String, Value>,
) -> Result<&'a [u8], String> {
    let off = obj
        .get("off")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .ok_or_else(|| "missing binary offset".to_owned())?;
    let len = obj
        .get("len")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .ok_or_else(|| "missing binary length".to_owned())?;
    let end = off
        .checked_add(len)
        .ok_or_else(|| "binary slice overflow".to_owned())?;
    tail.get(off..end)
        .ok_or_else(|| "binary slice out of bounds".to_owned())
}

fn parse_valid(obj: &serde_json::Map<String, Value>) -> Option<Vec<bool>> {
    obj.get("valid")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| v.as_bool().unwrap_or(false)).collect())
}

fn decode_table(obj: &serde_json::Map<String, Value>, tail: &[u8]) -> Result<HostValue, String> {
    let row_count = obj
        .get("rowCount")
        .and_then(Value::as_u64)
        .and_then(|v| usize::try_from(v).ok())
        .ok_or_else(|| "table missing rowCount".to_owned())?;
    let cols_json = obj
        .get("columns")
        .and_then(Value::as_array)
        .ok_or_else(|| "table missing columns".to_owned())?;
    let mut columns = Vec::with_capacity(cols_json.len());
    for col_val in cols_json {
        let col_obj = col_val
            .as_object()
            .ok_or_else(|| "table column must be object".to_owned())?;
        let name = col_obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "table column missing name".to_owned())?
            .to_owned();
        let kind = col_obj
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| "table column missing kind".to_owned())?;
        let valid = parse_valid(col_obj);
        let data = match kind {
            "nulls" => ColumnData::Nulls,
            "f64" => {
                let raw = slice_tail(tail, col_obj)?;
                if !raw.len().is_multiple_of(8) {
                    return Err("f64 column byte length not multiple of 8".to_owned());
                }
                let values = raw
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|b| f64::from_le_bytes(*b))
                    .collect();
                ColumnData::F64 { values, valid }
            }
            "i128" => {
                let arr = col_obj
                    .get("values")
                    .and_then(Value::as_array)
                    .ok_or_else(|| "i128 column missing values".to_owned())?;
                let mut values = Vec::with_capacity(arr.len());
                for item in arr {
                    let s = item
                        .as_str()
                        .ok_or_else(|| "i128 value must be string".to_owned())?;
                    values.push(s.parse::<i128>().map_err(|e| e.to_string())?);
                }
                ColumnData::I128 { values, valid }
            }
            "bool" => {
                let arr = col_obj
                    .get("values")
                    .and_then(Value::as_array)
                    .ok_or_else(|| "bool column missing values".to_owned())?;
                let values = arr.iter().map(|v| v.as_bool().unwrap_or(false)).collect();
                ColumnData::Bool { values, valid }
            }
            "str" => {
                let arr = col_obj
                    .get("values")
                    .and_then(Value::as_array)
                    .ok_or_else(|| "str column missing values".to_owned())?;
                let values = arr
                    .iter()
                    .map(|v| v.as_str().unwrap_or("").to_owned())
                    .collect();
                ColumnData::Str { values, valid }
            }
            "any" => {
                let arr = col_obj
                    .get("values")
                    .and_then(Value::as_array)
                    .ok_or_else(|| "any column missing values".to_owned())?;
                let mut values = Vec::with_capacity(arr.len());
                for item in arr {
                    values.push(tagged_to_host(item, tail)?);
                }
                ColumnData::Any(values)
            }
            other => return Err(format!("unknown column kind `{other}`")),
        };
        columns.push(Column { name, data });
    }
    Ok(HostValue::Table(Table { row_count, columns }))
}

#[expect(
    clippy::too_many_lines,
    reason = "decodes all HostValue tagged JSON variants"
)]
fn tagged_to_host(val: &Value, tail: &[u8]) -> Result<HostValue, String> {
    match val {
        Value::Null => Ok(HostValue::Null),
        Value::Bool(b) => Ok(HostValue::Bool(*b)),
        Value::Number(n) => Ok(HostValue::Num(n.as_f64().unwrap_or(0.0))),
        Value::String(s) => Ok(HostValue::Str(s.clone())),
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(tagged_to_host(item, tail)?);
            }
            Ok(HostValue::List(out))
        }
        Value::Object(map) => {
            if let Some(tag) = map.get("$vh").and_then(Value::as_str) {
                return match tag {
                    "f64" => {
                        let s = map.get("v").and_then(Value::as_str).unwrap_or("NaN");
                        let v = match s {
                            "Inf" => f64::INFINITY,
                            "-Inf" => f64::NEG_INFINITY,
                            "-0" => -0.0,
                            _ => f64::NAN,
                        };
                        Ok(HostValue::Num(v))
                    }
                    "bigint" => {
                        let s = map
                            .get("v")
                            .and_then(Value::as_str)
                            .ok_or_else(|| "bigint missing string".to_owned())?;
                        s.parse::<i128>().map_or_else(
                            |_| {
                                s.parse::<u128>().map_or_else(
                                    |_| Err(format!("bigint out of 128-bit range: {s}")),
                                    |u| Ok(HostValue::Wide(u)),
                                )
                            },
                            |i| Ok(HostValue::Int(i)),
                        )
                    }
                    "array" => {
                        let kind_u8 = map
                            .get("kind")
                            .and_then(Value::as_u64)
                            .and_then(|v| u8::try_from(v).ok())
                            .ok_or_else(|| "array missing kind".to_owned())?;
                        let kind = ArrayKind::from_tag(kind_u8)
                            .ok_or_else(|| format!("unknown array kind {kind_u8}"))?;
                        let bytes = slice_tail(tail, map)?.to_vec();
                        Ok(HostValue::Array { kind, bytes })
                    }
                    "table" => decode_table(map, tail),
                    "enum" => {
                        let name = map.get("name").and_then(Value::as_str).map(str::to_owned);
                        let inner = map.get("value").unwrap_or(&Value::Null);
                        Ok(HostValue::Enum {
                            name,
                            value: Box::new(tagged_to_host(inner, tail)?),
                        })
                    }
                    "map" => {
                        let entries_json = map
                            .get("entries")
                            .and_then(Value::as_array)
                            .ok_or_else(|| "map missing entries".to_owned())?;
                        let mut entries = Vec::with_capacity(entries_json.len());
                        for pair in entries_json {
                            let arr = pair
                                .as_array()
                                .filter(|a| a.len() == 2)
                                .ok_or_else(|| "map entry must be [k, v]".to_owned())?;
                            entries.push((
                                tagged_to_host(&arr[0], tail)?,
                                tagged_to_host(&arr[1], tail)?,
                            ));
                        }
                        Ok(HostValue::Map(entries))
                    }
                    "rec" => {
                        let entries_json = map
                            .get("entries")
                            .and_then(Value::as_array)
                            .ok_or_else(|| "rec missing entries".to_owned())?;
                        let mut members = Vec::with_capacity(entries_json.len());
                        for pair in entries_json {
                            let arr = pair
                                .as_array()
                                .filter(|a| a.len() == 2)
                                .ok_or_else(|| "rec entry must be [k, v]".to_owned())?;
                            let key = arr[0]
                                .as_str()
                                .ok_or_else(|| "rec key must be string".to_owned())?
                                .to_owned();
                            members.push((key, tagged_to_host(&arr[1], tail)?));
                        }
                        Ok(HostValue::Record(members))
                    }
                    "raw" => Err("raw splice inside HostValue".to_owned()),
                    other => Err(format!("unknown $vh tag `{other}`")),
                };
            }
            let mut members = Vec::with_capacity(map.len());
            for (k, v) in map {
                members.push((k.clone(), tagged_to_host(v, tail)?));
            }
            Ok(HostValue::Record(members))
        }
    }
}

fn write_u32(out: &mut Vec<u8>, n: usize) {
    let n = u32::try_from(n).unwrap_or(u32::MAX);
    out.extend_from_slice(&n.to_le_bytes());
}

fn write_str(out: &mut Vec<u8>, s: &str) {
    write_u32(out, s.len());
    out.extend_from_slice(s.as_bytes());
}

/// Encodes `val` into `microscope_visual_v1` bytes, splicing any `{"$vh":"raw"}`
/// node verbatim from `tail` at any nesting depth without re-decoding its bytes.
#[expect(
    clippy::too_many_lines,
    reason = "handles recursive containers supporting raw byte splicing"
)]
fn encode_tagged(val: &Value, tail: &[u8], out: &mut Vec<u8>) -> Result<(), String> {
    if let Value::Object(map) = val {
        match map.get("$vh").and_then(Value::as_str) {
            Some("raw") => {
                let bytes = slice_tail(tail, map)?;
                out.extend_from_slice(bytes);
                return Ok(());
            }
            Some("rec") => {
                let entries_json = map
                    .get("entries")
                    .and_then(Value::as_array)
                    .ok_or_else(|| "rec missing entries".to_owned())?;
                out.push(8);
                write_u32(out, entries_json.len());
                for pair in entries_json {
                    let arr = pair
                        .as_array()
                        .filter(|a| a.len() == 2)
                        .ok_or_else(|| "rec entry must be [k, v]".to_owned())?;
                    let key = arr[0]
                        .as_str()
                        .ok_or_else(|| "rec key must be string".to_owned())?;
                    write_str(out, key);
                    encode_tagged(&arr[1], tail, out)?;
                }
                return Ok(());
            }
            Some("enum") => {
                out.push(11);
                if let Some(name) = map.get("name").and_then(Value::as_str) {
                    out.push(1);
                    write_str(out, name);
                } else {
                    out.push(0);
                }
                let inner = map.get("value").unwrap_or(&Value::Null);
                encode_tagged(inner, tail, out)?;
                return Ok(());
            }
            Some("map") => {
                let entries_json = map
                    .get("entries")
                    .and_then(Value::as_array)
                    .ok_or_else(|| "map missing entries".to_owned())?;
                out.push(12);
                write_u32(out, entries_json.len());
                for pair in entries_json {
                    let arr = pair
                        .as_array()
                        .filter(|a| a.len() == 2)
                        .ok_or_else(|| "map entry must be [k, v]".to_owned())?;
                    encode_tagged(&arr[0], tail, out)?;
                    encode_tagged(&arr[1], tail, out)?;
                }
                return Ok(());
            }
            Some("table") => {
                let row_count = map
                    .get("rowCount")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                    .ok_or_else(|| "table missing rowCount".to_owned())?;
                let cols_json = map
                    .get("columns")
                    .and_then(Value::as_array)
                    .ok_or_else(|| "table missing columns".to_owned())?;
                out.push(10);
                write_u32(out, row_count);
                write_u32(out, cols_json.len());
                for col_val in cols_json {
                    let col_obj = col_val
                        .as_object()
                        .ok_or_else(|| "table column must be object".to_owned())?;
                    let name = col_obj
                        .get("name")
                        .and_then(Value::as_str)
                        .ok_or_else(|| "table column missing name".to_owned())?;
                    let kind = col_obj
                        .get("kind")
                        .and_then(Value::as_str)
                        .ok_or_else(|| "table column missing kind".to_owned())?;
                    if kind == "any" {
                        write_str(out, name);
                        out.push(5);
                        let arr = col_obj
                            .get("values")
                            .and_then(Value::as_array)
                            .ok_or_else(|| "any column missing values".to_owned())?;
                        for item in arr {
                            encode_tagged(item, tail, out)?;
                        }
                    } else {
                        let single = serde_json::Map::from_iter([
                            ("rowCount".to_owned(), Value::from(row_count)),
                            ("columns".to_owned(), Value::Array(vec![col_val.clone()])),
                        ]);
                        let tbl = decode_table(&single, tail)?;
                        let encoded = encode_value(&tbl);
                        out.extend_from_slice(&encoded[9..]);
                    }
                }
                return Ok(());
            }
            None => {
                out.push(8);
                write_u32(out, map.len());
                for (k, v) in map {
                    write_str(out, k);
                    encode_tagged(v, tail, out)?;
                }
                return Ok(());
            }
            Some(_) => {}
        }
    } else if let Value::Array(items) = val {
        out.push(7);
        write_u32(out, items.len());
        for item in items {
            encode_tagged(item, tail, out)?;
        }
        return Ok(());
    }
    let host = tagged_to_host(val, tail)?;
    out.extend_from_slice(&encode_value(&host));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_value_splices_raw_bytes_and_matches_native() {
        let inner = HostValue::Record(vec![("a".to_owned(), HostValue::Num(42.0))]);
        let inner_bytes = encode_value(&inner);
        let req = serde_json::json!({
            "input": { "$vh": "raw", "off": 0, "len": inner_bytes.len() },
            "flag": true,
            "big": { "$vh": "bigint", "v": "1700000000000000001" },
            "wrapped_enum": { "$vh": "enum", "name": "Some", "value": { "$vh": "raw", "off": 0, "len": inner_bytes.len() } },
            "wrapped_map": { "$vh": "map", "entries": [["k", { "$vh": "raw", "off": 0, "len": inner_bytes.len() }]] },
            "wrapped_tbl": {
                "$vh": "table",
                "rowCount": 1,
                "columns": [
                    { "name": "raw_col", "kind": "any", "values": [{ "$vh": "raw", "off": 0, "len": inner_bytes.len() }] }
                ]
            }
        });
        let req_bytes = serde_json::to_vec(&req).expect("serialize");
        let resp = handle_encode_value(&req_bytes, &inner_bytes).expect("encode");
        let decoded = microscope_visual::decode_value(&resp.binary).expect("decode");
        assert_eq!(
            decoded,
            HostValue::Record(vec![
                ("big".to_owned(), HostValue::Int(1_700_000_000_000_000_001)),
                ("flag".to_owned(), HostValue::Bool(true)),
                ("input".to_owned(), inner.clone()),
                (
                    "wrapped_enum".to_owned(),
                    HostValue::Enum {
                        name: Some("Some".to_owned()),
                        value: Box::new(inner.clone()),
                    }
                ),
                (
                    "wrapped_map".to_owned(),
                    HostValue::Map(vec![(HostValue::Str("k".to_owned()), inner.clone())])
                ),
                (
                    "wrapped_tbl".to_owned(),
                    HostValue::Table(Table {
                        row_count: 1,
                        columns: vec![Column {
                            name: "raw_col".to_owned(),
                            data: ColumnData::Any(vec![inner]),
                        }],
                    })
                ),
            ])
        );
    }
}
