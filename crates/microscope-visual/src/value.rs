//! `microscope_visual_v1` binary input encoding (Host -> Guest).
//!
//! Supports tagged values, typed arrays, columnar tables (`Tag::Table = 10`)
//! for dashboard rows and profile frames, first-class enums (`Tag::Enum = 11`),
//! and first-class maps (`Tag::Map = 12`).

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ArrayKind {
    U8 = 0,
    U8Clamped = 1,
    I8 = 2,
    U16 = 3,
    I16 = 4,
    U32 = 5,
    I32 = 6,
    U64 = 7,
    I64 = 8,
    F32 = 9,
    F64 = 10,
}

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
        HostValue::Null => out.push(0),
        HostValue::Bool(false) => out.push(1),
        HostValue::Bool(true) => out.push(2),
        HostValue::Num(v) => {
            out.push(3);
            out.extend_from_slice(&v.to_le_bytes());
        }
        HostValue::Int(v) => {
            out.push(4);
            out.extend_from_slice(&v.to_le_bytes());
        }
        HostValue::Wide(v) => {
            out.push(5);
            out.extend_from_slice(&v.to_le_bytes());
        }
        HostValue::Str(s) => {
            out.push(6);
            write_str(out, s);
        }
        HostValue::List(items) => {
            out.push(7);
            write_u32(out, items.len());
            for item in items {
                write_value(out, item);
            }
        }
        HostValue::Record(members) => {
            out.push(8);
            write_u32(out, members.len());
            for (name, member) in members {
                write_str(out, name);
                write_value(out, member);
            }
        }
        HostValue::Array { kind, bytes } => {
            out.push(9);
            out.push(*kind as u8);
            write_u32(out, bytes.len());
            out.extend_from_slice(bytes);
        }
        HostValue::Table(table) => {
            out.push(10);
            write_u32(out, table.row_count);
            write_u32(out, table.columns.len());
            for col in &table.columns {
                write_str(out, &col.name);
                write_column(out, &col.data);
            }
        }
        HostValue::Enum { name, value } => {
            out.push(11);
            if let Some(name) = name {
                out.push(1);
                write_str(out, name);
            } else {
                out.push(0);
            }
            write_value(out, value);
        }
        HostValue::Map(entries) => {
            out.push(12);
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
        ColumnData::Nulls => out.push(0),
        ColumnData::F64 { values, valid } => {
            out.push(1);
            write_validity(out, valid.as_deref());
            for v in values {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        ColumnData::I128 { values, valid } => {
            out.push(2);
            write_validity(out, valid.as_deref());
            for v in values {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        ColumnData::Bool { values, valid } => {
            out.push(3);
            write_validity(out, valid.as_deref());
            write_bitmap(out, values);
        }
        ColumnData::Str { values, valid } => {
            out.push(4);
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
            out.push(5);
            for v in values {
                write_value(out, v);
            }
        }
    }
}
