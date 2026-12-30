//! `microscope_visual_v1` binary input encoding (Host -> Guest).
//!
//! Supports tagged values, typed arrays, columnar tables (`Tag::Table = 10`)
//! for dashboard rows and profile frames, first-class enums (`Tag::Enum = 11`),
//! and first-class maps (`Tag::Map = 12`).

use crate::Error;
use crate::decode::Reader;
use crate::wire_spec::{MAX_VALUE_DEPTH, column_tag, value_tag};

pub use crate::wire_spec::ArrayKind;

#[derive(Clone, Debug, PartialEq)]
pub enum ColumnData {
    Nulls,
    F64 {
        values: Vec<f64>,
        valid: Option<Vec<bool>>,
    },
    I128 {
        values: Vec<i128>,
        valid: Option<Vec<bool>>,
    },
    Bool {
        values: Vec<bool>,
        valid: Option<Vec<bool>>,
    },
    Str {
        values: Vec<String>,
        valid: Option<Vec<bool>>,
    },
    Any(Vec<HostValue>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    pub data: ColumnData,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Table {
    pub row_count: usize,
    pub columns: Vec<Column>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum HostValue {
    Null,
    Bool(bool),
    Num(f64),
    Int(i128),
    Wide(u128),
    Str(String),
    List(Vec<Self>),
    Record(Vec<(String, Self)>),
    Array {
        kind: ArrayKind,
        bytes: Vec<u8>,
    },
    Table(Table),
    Enum {
        name: Option<String>,
        value: Box<Self>,
    },
    Map(Vec<(Self, Self)>),
}

#[must_use]
pub fn encode_value(value: &HostValue) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    write_value(&mut out, value);
    out
}

fn write_u32(out: &mut Vec<u8>, n: usize) {
    let n = u32::try_from(n).unwrap_or(u32::MAX);
    out.extend_from_slice(&n.to_le_bytes());
}

fn write_str(out: &mut Vec<u8>, s: &str) {
    write_u32(out, s.len());
    out.extend_from_slice(s.as_bytes());
}

fn write_bitmap(out: &mut Vec<u8>, bits: &[bool]) {
    let byte_len = bits.len().div_ceil(8);
    let start = out.len();
    out.resize(start + byte_len, 0);
    for (i, &bit) in bits.iter().enumerate() {
        if bit && let Some(slot) = out.get_mut(start + (i / 8)) {
            *slot |= 1_u8 << (i % 8);
        }
    }
}

fn write_validity(out: &mut Vec<u8>, valid: Option<&[bool]>) {
    if let Some(bits) = valid {
        out.push(1);
        write_bitmap(out, bits);
    } else {
        out.push(0);
    }
}

fn write_value(out: &mut Vec<u8>, value: &HostValue) {
    match value {
        HostValue::Null => out.push(value_tag::NULL),
        HostValue::Bool(false) => out.push(value_tag::FALSE),
        HostValue::Bool(true) => out.push(value_tag::TRUE),
        HostValue::Num(v) => {
            out.push(value_tag::NUM);
            out.extend_from_slice(&v.to_le_bytes());
        }
        HostValue::Int(v) => {
            out.push(value_tag::INT);
            out.extend_from_slice(&v.to_le_bytes());
        }
        HostValue::Wide(v) => {
            out.push(value_tag::WIDE);
            out.extend_from_slice(&v.to_le_bytes());
        }
        HostValue::Str(s) => {
            out.push(value_tag::STR);
            write_str(out, s);
        }
        HostValue::List(items) => {
            out.push(value_tag::LIST);
            write_u32(out, items.len());
            for item in items {
                write_value(out, item);
            }
        }
        HostValue::Record(members) => {
            out.push(value_tag::RECORD);
            write_u32(out, members.len());
            for (name, member) in members {
                write_str(out, name);
                write_value(out, member);
            }
        }
        HostValue::Array { kind, bytes } => {
            out.push(value_tag::ARRAY);
            out.push(*kind as u8);
            write_u32(out, bytes.len());
            out.extend_from_slice(bytes);
        }
        HostValue::Table(table) => {
            out.push(value_tag::TABLE);
            write_u32(out, table.row_count);
            write_u32(out, table.columns.len());
            for col in &table.columns {
                write_str(out, &col.name);
                write_column(out, &col.data);
            }
        }
        HostValue::Enum { name, value } => {
            out.push(value_tag::ENUM);
            if let Some(name) = name {
                out.push(1);
                write_str(out, name);
            } else {
                out.push(0);
            }
            write_value(out, value);
        }
        HostValue::Map(entries) => {
            out.push(value_tag::MAP);
            write_u32(out, entries.len());
            for (k, v) in entries {
                write_value(out, k);
                write_value(out, v);
            }
        }
    }
}

fn write_column(out: &mut Vec<u8>, data: &ColumnData) {
    match data {
        ColumnData::Nulls => out.push(column_tag::NULLS),
        ColumnData::F64 { values, valid } => {
            out.push(column_tag::F64);
            write_validity(out, valid.as_deref());
            for v in values {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        ColumnData::I128 { values, valid } => {
            out.push(column_tag::I128);
            write_validity(out, valid.as_deref());
            for v in values {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        ColumnData::Bool { values, valid } => {
            out.push(column_tag::BOOL);
            write_validity(out, valid.as_deref());
            write_bitmap(out, values);
        }
        ColumnData::Str { values, valid } => {
            out.push(column_tag::STR);
            write_validity(out, valid.as_deref());
            let mut total = 0_usize;
            write_u32(out, 0);
            for s in values {
                total = total.saturating_add(s.len());
                write_u32(out, total);
            }
            for s in values {
                out.extend_from_slice(s.as_bytes());
            }
        }
        ColumnData::Any(values) => {
            out.push(column_tag::ANY);
            for v in values {
                write_value(out, v);
            }
        }
    }
}

/// Decodes a `microscope_visual_v1` binary value back into a [`HostValue`].
pub fn decode_value(bytes: &[u8]) -> Result<HostValue, Error> {
    let mut reader = Reader::new(bytes, "value ends early");
    let value = read_value(&mut reader, 0)?;
    if reader.remaining() != 0 {
        return Err(Error::Invalid(format!(
            "{} trailing byte(s) after value",
            reader.remaining()
        )));
    }
    Ok(value)
}

fn read_count(r: &mut Reader<'_>) -> Result<usize, Error> {
    usize::try_from(r.u32()?).map_err(|_| Error::Invalid("count overflows usize".to_owned()))
}

fn read_string(r: &mut Reader<'_>) -> Result<String, Error> {
    let len = read_count(r)?;
    let raw = r.take(len)?;
    std::str::from_utf8(raw)
        .map(str::to_owned)
        .map_err(|_| Error::Invalid("string is not valid UTF-8".to_owned()))
}

fn read_bitmap(r: &mut Reader<'_>, bits: usize) -> Result<Vec<bool>, Error> {
    let raw = r.take(bits.div_ceil(8))?;
    let mut out = Vec::with_capacity(bits);
    for i in 0..bits {
        let byte = raw.get(i / 8).copied().unwrap_or(0);
        out.push((byte >> (i % 8)) & 1 == 1);
    }
    Ok(out)
}

fn read_validity(r: &mut Reader<'_>, row_count: usize) -> Result<Option<Vec<bool>>, Error> {
    match r.byte()? {
        0 => Ok(None),
        1 => Ok(Some(read_bitmap(r, row_count)?)),
        tag => Err(Error::Invalid(format!("invalid validity tag {tag}"))),
    }
}

fn read_table(r: &mut Reader<'_>, depth: usize) -> Result<Table, Error> {
    let row_count = read_count(r)?;
    let col_count = read_count(r)?;
    let mut columns = Vec::with_capacity(col_count.min(256));
    for _ in 0..col_count {
        let name = read_string(r)?;
        let data = match r.byte()? {
            column_tag::NULLS => ColumnData::Nulls,
            column_tag::F64 => {
                let valid = read_validity(r, row_count)?;
                let byte_len = row_count
                    .checked_mul(8)
                    .ok_or_else(|| Error::Invalid("column length overflow".to_owned()))?;
                let raw = r.take(byte_len)?;
                let mut values = Vec::with_capacity(row_count);
                for chunk in raw.as_chunks::<8>().0 {
                    values.push(f64::from_le_bytes(*chunk));
                }
                ColumnData::F64 { values, valid }
            }
            column_tag::I128 => {
                let valid = read_validity(r, row_count)?;
                let byte_len = row_count
                    .checked_mul(16)
                    .ok_or_else(|| Error::Invalid("column length overflow".to_owned()))?;
                let raw = r.take(byte_len)?;
                let mut values = Vec::with_capacity(row_count);
                for chunk in raw.as_chunks::<16>().0 {
                    values.push(i128::from_le_bytes(*chunk));
                }
                ColumnData::I128 { values, valid }
            }
            column_tag::BOOL => {
                let valid = read_validity(r, row_count)?;
                let values = read_bitmap(r, row_count)?;
                ColumnData::Bool { values, valid }
            }
            column_tag::STR => {
                let valid = read_validity(r, row_count)?;
                let offset_count = row_count
                    .checked_add(1)
                    .ok_or_else(|| Error::Invalid("offset count overflow".to_owned()))?;
                let offset_bytes = offset_count
                    .checked_mul(4)
                    .ok_or_else(|| Error::Invalid("offset bytes overflow".to_owned()))?;
                let raw_offsets = r.take(offset_bytes)?;
                let mut offsets = Vec::with_capacity(offset_count);
                let mut prev = 0_usize;
                for chunk in raw_offsets.as_chunks::<4>().0 {
                    let off = usize::try_from(u32::from_le_bytes(*chunk))
                        .map_err(|_| Error::Invalid("offset overflows usize".to_owned()))?;
                    if off < prev {
                        return Err(Error::Invalid(
                            "string offsets are not monotonic".to_owned(),
                        ));
                    }
                    prev = off;
                    offsets.push(off);
                }
                let data = r.take(prev)?;
                let mut values = Vec::with_capacity(row_count);
                for pair in offsets.windows(2) {
                    let (start, end) = (pair[0], pair[1]);
                    let slice = data
                        .get(start..end)
                        .ok_or_else(|| Error::Invalid("string offset out of bounds".to_owned()))?;
                    let s = std::str::from_utf8(slice)
                        .map_err(|_| Error::Invalid("string is not valid UTF-8".to_owned()))?;
                    values.push(s.to_owned());
                }
                ColumnData::Str { values, valid }
            }
            column_tag::ANY => {
                let mut values = Vec::with_capacity(row_count.min(1024));
                for _ in 0..row_count {
                    values.push(read_value(r, depth + 1)?);
                }
                ColumnData::Any(values)
            }
            tag => return Err(Error::Invalid(format!("unknown column kind {tag}"))),
        };
        columns.push(Column { name, data });
    }
    Ok(Table { row_count, columns })
}

fn read_value(r: &mut Reader<'_>, depth: usize) -> Result<HostValue, Error> {
    if depth > MAX_VALUE_DEPTH {
        return Err(Error::Invalid(format!(
            "values nest more than {MAX_VALUE_DEPTH} deep"
        )));
    }
    match r.byte()? {
        value_tag::NULL => Ok(HostValue::Null),
        value_tag::FALSE => Ok(HostValue::Bool(false)),
        value_tag::TRUE => Ok(HostValue::Bool(true)),
        value_tag::NUM => Ok(HostValue::Num(r.f64()?)),
        value_tag::INT => Ok(HostValue::Int(r.i128()?)),
        value_tag::WIDE => Ok(HostValue::Wide(r.u128()?)),
        value_tag::STR => Ok(HostValue::Str(read_string(r)?)),
        value_tag::LIST => {
            let count = read_count(r)?;
            let mut items = Vec::with_capacity(count.min(1024));
            for _ in 0..count {
                items.push(read_value(r, depth + 1)?);
            }
            Ok(HostValue::List(items))
        }
        value_tag::RECORD => {
            let count = read_count(r)?;
            let mut members = Vec::with_capacity(count.min(1024));
            for _ in 0..count {
                let name = read_string(r)?;
                let value = read_value(r, depth + 1)?;
                members.push((name, value));
            }
            Ok(HostValue::Record(members))
        }
        value_tag::ARRAY => {
            let kind_tag = r.byte()?;
            let kind = ArrayKind::from_tag(kind_tag)
                .ok_or_else(|| Error::Invalid(format!("unknown array kind {kind_tag}")))?;
            let byte_len = read_count(r)?;
            if !byte_len.is_multiple_of(kind.element_size()) {
                return Err(Error::Invalid(format!(
                    "array byte length {byte_len} is not a multiple of {}",
                    kind.element_size()
                )));
            }
            let bytes = r.take(byte_len)?.to_vec();
            Ok(HostValue::Array { kind, bytes })
        }
        value_tag::TABLE => Ok(HostValue::Table(read_table(r, depth)?)),
        value_tag::ENUM => {
            let name = match r.byte()? {
                0 => None,
                1 => Some(read_string(r)?),
                tag => return Err(Error::Invalid(format!("invalid enum flag {tag}"))),
            };
            let value = Box::new(read_value(r, depth + 1)?);
            Ok(HostValue::Enum { name, value })
        }
        value_tag::MAP => {
            let count = read_count(r)?;
            let mut entries = Vec::with_capacity(count.min(1024));
            for _ in 0..count {
                let k = read_value(r, depth + 1)?;
                let v = read_value(r, depth + 1)?;
                entries.push((k, v));
            }
            Ok(HostValue::Map(entries))
        }
        tag => Err(Error::Invalid(format!("unknown value tag {tag}"))),
    }
}
