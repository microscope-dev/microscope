//! `microscope_visual_v1` binary input encoding (Host -> Guest).
//!
//! Supports tagged values, typed arrays, columnar tables (`Tag::Table = 10`)
//! for dashboard rows and profile frames, first-class enums (`Tag::Enum = 11`),
//! and first-class maps (`Tag::Map = 12`).

use crate::Error;

const MAX_VALUE_DEPTH: usize = 64;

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

impl ArrayKind {
    #[must_use]
    pub const fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::U8),
            1 => Some(Self::U8Clamped),
            2 => Some(Self::I8),
            3 => Some(Self::U16),
            4 => Some(Self::I16),
            5 => Some(Self::U32),
            6 => Some(Self::I32),
            7 => Some(Self::U64),
            8 => Some(Self::I64),
            9 => Some(Self::F32),
            10 => Some(Self::F64),
            _ => None,
        }
    }

    #[must_use]
    pub const fn element_size(self) -> usize {
        match self {
            Self::U8 | Self::U8Clamped | Self::I8 => 1,
            Self::U16 | Self::I16 => 2,
            Self::U32 | Self::I32 | Self::F32 => 4,
            Self::U64 | Self::I64 | Self::F64 => 8,
        }
    }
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

/// Decodes a `microscope_visual_v1` binary value back into a [`HostValue`].
pub fn decode_value(bytes: &[u8]) -> Result<HostValue, Error> {
    let mut reader = ValueReader { bytes, at: 0 };
    let value = reader.read_value(0)?;
    if reader.at != bytes.len() {
        return Err(Error::Invalid(format!(
            "{} trailing byte(s) after value",
            bytes.len() - reader.at
        )));
    }
    Ok(value)
}

struct ValueReader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> ValueReader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self
            .at
            .checked_add(n)
            .filter(|&end| end <= self.bytes.len())
            .ok_or_else(|| Error::Invalid("value ends early".to_owned()))?;
        let slice = self
            .bytes
            .get(self.at..end)
            .ok_or_else(|| Error::Invalid("value ends early".to_owned()))?;
        self.at = end;
        Ok(slice)
    }

    fn fixed<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        self.take(N)?
            .try_into()
            .map_err(|_| Error::Invalid("value ends early".to_owned()))
    }

    fn byte(&mut self) -> Result<u8, Error> {
        Ok(self.fixed::<1>()?[0])
    }

    fn count(&mut self) -> Result<usize, Error> {
        let n = u32::from_le_bytes(self.fixed()?);
        usize::try_from(n).map_err(|_| Error::Invalid("count overflows usize".to_owned()))
    }

    fn string(&mut self) -> Result<String, Error> {
        let len = self.count()?;
        let raw = self.take(len)?;
        std::str::from_utf8(raw)
            .map(str::to_owned)
            .map_err(|_| Error::Invalid("string is not valid UTF-8".to_owned()))
    }

    fn bitmap(&mut self, bits: usize) -> Result<Vec<bool>, Error> {
        let raw = self.take(bits.div_ceil(8))?;
        let mut out = Vec::with_capacity(bits);
        for i in 0..bits {
            let byte = raw.get(i / 8).copied().unwrap_or(0);
            out.push((byte >> (i % 8)) & 1 == 1);
        }
        Ok(out)
    }

    fn validity(&mut self, row_count: usize) -> Result<Option<Vec<bool>>, Error> {
        match self.byte()? {
            0 => Ok(None),
            1 => Ok(Some(self.bitmap(row_count)?)),
            tag => Err(Error::Invalid(format!("invalid validity tag {tag}"))),
        }
    }

    fn read_table(&mut self, depth: usize) -> Result<Table, Error> {
        let row_count = self.count()?;
        let col_count = self.count()?;
        let mut columns = Vec::with_capacity(col_count.min(256));
        for _ in 0..col_count {
            let name = self.string()?;
            let data = match self.byte()? {
                0 => ColumnData::Nulls,
                1 => {
                    let valid = self.validity(row_count)?;
                    let byte_len = row_count
                        .checked_mul(8)
                        .ok_or_else(|| Error::Invalid("column length overflow".to_owned()))?;
                    let raw = self.take(byte_len)?;
                    let mut values = Vec::with_capacity(row_count);
                    for chunk in raw.as_chunks::<8>().0 {
                        values.push(f64::from_le_bytes(*chunk));
                    }
                    ColumnData::F64 { values, valid }
                }
                2 => {
                    let valid = self.validity(row_count)?;
                    let byte_len = row_count
                        .checked_mul(16)
                        .ok_or_else(|| Error::Invalid("column length overflow".to_owned()))?;
                    let raw = self.take(byte_len)?;
                    let mut values = Vec::with_capacity(row_count);
                    for chunk in raw.as_chunks::<16>().0 {
                        values.push(i128::from_le_bytes(*chunk));
                    }
                    ColumnData::I128 { values, valid }
                }
                3 => {
                    let valid = self.validity(row_count)?;
                    let values = self.bitmap(row_count)?;
                    ColumnData::Bool { values, valid }
                }
                4 => {
                    let valid = self.validity(row_count)?;
                    let offset_count = row_count
                        .checked_add(1)
                        .ok_or_else(|| Error::Invalid("offset count overflow".to_owned()))?;
                    let offset_bytes = offset_count
                        .checked_mul(4)
                        .ok_or_else(|| Error::Invalid("offset bytes overflow".to_owned()))?;
                    let raw_offsets = self.take(offset_bytes)?;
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
                    let data = self.take(prev)?;
                    let mut values = Vec::with_capacity(row_count);
                    for pair in offsets.windows(2) {
                        let (start, end) = (pair[0], pair[1]);
                        let slice = data.get(start..end).ok_or_else(|| {
                            Error::Invalid("string offset out of bounds".to_owned())
                        })?;
                        let s = std::str::from_utf8(slice)
                            .map_err(|_| Error::Invalid("string is not valid UTF-8".to_owned()))?;
                        values.push(s.to_owned());
                    }
                    ColumnData::Str { values, valid }
                }
                5 => {
                    let mut values = Vec::with_capacity(row_count.min(1024));
                    for _ in 0..row_count {
                        values.push(self.read_value(depth + 1)?);
                    }
                    ColumnData::Any(values)
                }
                tag => return Err(Error::Invalid(format!("unknown column kind {tag}"))),
            };
            columns.push(Column { name, data });
        }
        Ok(Table { row_count, columns })
    }

    fn read_value(&mut self, depth: usize) -> Result<HostValue, Error> {
        if depth > MAX_VALUE_DEPTH {
            return Err(Error::Invalid(format!(
                "values nest more than {MAX_VALUE_DEPTH} deep"
            )));
        }
        match self.byte()? {
            0 => Ok(HostValue::Null),
            1 => Ok(HostValue::Bool(false)),
            2 => Ok(HostValue::Bool(true)),
            3 => Ok(HostValue::Num(f64::from_le_bytes(self.fixed()?))),
            4 => Ok(HostValue::Int(i128::from_le_bytes(self.fixed()?))),
            5 => Ok(HostValue::Wide(u128::from_le_bytes(self.fixed()?))),
            6 => Ok(HostValue::Str(self.string()?)),
            7 => {
                let count = self.count()?;
                let mut items = Vec::with_capacity(count.min(1024));
                for _ in 0..count {
                    items.push(self.read_value(depth + 1)?);
                }
                Ok(HostValue::List(items))
            }
            8 => {
                let count = self.count()?;
                let mut members = Vec::with_capacity(count.min(1024));
                for _ in 0..count {
                    let name = self.string()?;
                    let value = self.read_value(depth + 1)?;
                    members.push((name, value));
                }
                Ok(HostValue::Record(members))
            }
            9 => {
                let kind_tag = self.byte()?;
                let kind = ArrayKind::from_tag(kind_tag)
                    .ok_or_else(|| Error::Invalid(format!("unknown array kind {kind_tag}")))?;
                let byte_len = self.count()?;
                if !byte_len.is_multiple_of(kind.element_size()) {
                    return Err(Error::Invalid(format!(
                        "array byte length {byte_len} is not a multiple of {}",
                        kind.element_size()
                    )));
                }
                let bytes = self.take(byte_len)?.to_vec();
                Ok(HostValue::Array { kind, bytes })
            }
            10 => Ok(HostValue::Table(self.read_table(depth)?)),
            11 => {
                let name = match self.byte()? {
                    0 => None,
                    1 => Some(self.string()?),
                    tag => return Err(Error::Invalid(format!("invalid enum flag {tag}"))),
                };
                let value = Box::new(self.read_value(depth + 1)?);
                Ok(HostValue::Enum { name, value })
            }
            12 => {
                let count = self.count()?;
                let mut entries = Vec::with_capacity(count.min(1024));
                for _ in 0..count {
                    let k = self.read_value(depth + 1)?;
                    let v = self.read_value(depth + 1)?;
                    entries.push((k, v));
                }
                Ok(HostValue::Map(entries))
            }
            tag => Err(Error::Invalid(format!("unknown value tag {tag}"))),
        }
    }
}
