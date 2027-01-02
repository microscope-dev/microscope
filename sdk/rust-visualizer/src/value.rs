//! Raw `microscope_visual_v1` input reader: tagged values, typed arrays,
//! columnar tables (tag 10), enums (tag 11), and maps (tag 12).

use crate::wire_spec::{MAX_VALUE_DEPTH, column_tag, value_tag};
use crate::{Color, Result, text::num, time::Zones};

pub use crate::wire_spec::ArrayKind as Kind;

/// A typed array, as raw little-endian bytes.
#[derive(Clone, Copy, Debug)]
pub struct Array<'a> {
    pub kind: Kind,
    pub bytes: &'a [u8],
}

impl<'a> Array<'a> {
    pub fn len(&self) -> usize {
        self.bytes.len() / self.kind.size()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn at(&self, i: usize) -> Value<'a> {
        let size = self.kind.size();
        let mut b = [0; 8];
        b[..size].copy_from_slice(&self.bytes[i * size..][..size]);
        let raw = u64::from_le_bytes(b);
        Value::Num(match self.kind {
            Kind::U8 | Kind::U8Clamped | Kind::U16 | Kind::U32 => raw as f64,
            Kind::I8 => f64::from(raw as i8),
            Kind::I16 => f64::from(raw as i16),
            Kind::I32 => f64::from(raw as i32),
            Kind::F32 => f64::from(f32::from_bits(raw as u32)),
            Kind::F64 => f64::from_bits(raw),
            Kind::U64 => return Value::Int(raw.into()),
            Kind::I64 => return Value::Int((raw as i64).into()),
        })
    }
}

#[derive(Clone, Debug)]
pub enum ColumnData<'a> {
    Nulls,
    F64 {
        valid: Option<&'a [u8]>,
        bytes: &'a [u8],
    },
    I128 {
        valid: Option<&'a [u8]>,
        bytes: &'a [u8],
    },
    Bool {
        valid: Option<&'a [u8]>,
        bits: &'a [u8],
    },
    Str {
        valid: Option<&'a [u8]>,
        offsets: &'a [u8],
        data: &'a [u8],
    },
    Any(Vec<Value<'a>>),
}

impl<'a> ColumnData<'a> {
    fn is_valid(valid: Option<&'a [u8]>, row: usize) -> bool {
        match valid {
            None => true,
            Some(bits) => (bits[row / 8] >> (row % 8)) & 1 == 1,
        }
    }

    pub fn f64_at(&self, row: usize) -> Option<f64> {
        match self {
            Self::F64 { valid, bytes } => {
                if !Self::is_valid(*valid, row) {
                    return None;
                }
                let off = row * 8;
                let b: [u8; 8] = bytes.get(off..off + 8)?.try_into().ok()?;
                Some(f64::from_le_bytes(b))
            }
            Self::I128 { valid, bytes } => {
                if !Self::is_valid(*valid, row) {
                    return None;
                }
                let off = row * 16;
                let b: [u8; 16] = bytes.get(off..off + 16)?.try_into().ok()?;
                Some(i128::from_le_bytes(b) as f64)
            }
            Self::Any(values) => values.get(row).and_then(Value::number),
            _ => None,
        }
    }

    pub fn str_at(&self, row: usize) -> Option<&'a str> {
        match self {
            Self::Str {
                valid,
                offsets,
                data,
            } => {
                if !Self::is_valid(*valid, row) {
                    return None;
                }
                let off = row * 4;
                let o0 = u32::from_le_bytes(offsets.get(off..off + 4)?.try_into().ok()?) as usize;
                let o1 =
                    u32::from_le_bytes(offsets.get(off + 4..off + 8)?.try_into().ok()?) as usize;
                data.get(o0..o1).and_then(|s| std::str::from_utf8(s).ok())
            }
            Self::Any(values) => values.get(row).and_then(Value::as_str),
            _ => None,
        }
    }

    pub fn cell(&self, row: usize) -> Value<'a> {
        match self {
            Self::Nulls => Value::Null,
            Self::F64 { valid, bytes } => {
                if !Self::is_valid(*valid, row) {
                    return Value::Null;
                }
                let b: [u8; 8] = bytes[row * 8..row * 8 + 8].try_into().unwrap_or([0; 8]);
                Value::Num(f64::from_le_bytes(b))
            }
            Self::I128 { valid, bytes } => {
                if !Self::is_valid(*valid, row) {
                    return Value::Null;
                }
                let b: [u8; 16] = bytes[row * 16..row * 16 + 16].try_into().unwrap_or([0; 16]);
                Value::Int(i128::from_le_bytes(b))
            }
            Self::Bool { valid, bits } => {
                if !Self::is_valid(*valid, row) {
                    return Value::Null;
                }
                Value::Bool((bits[row / 8] >> (row % 8)) & 1 == 1)
            }
            Self::Str {
                valid,
                offsets,
                data,
            } => {
                if !Self::is_valid(*valid, row) {
                    return Value::Null;
                }
                let o0 =
                    u32::from_le_bytes(offsets[row * 4..row * 4 + 4].try_into().unwrap_or([0; 4]))
                        as usize;
                let o1 = u32::from_le_bytes(
                    offsets[(row + 1) * 4..(row + 1) * 4 + 4]
                        .try_into()
                        .unwrap_or([0; 4]),
                ) as usize;
                match data.get(o0..o1).and_then(|s| std::str::from_utf8(s).ok()) {
                    Some(s) => Value::Str(s),
                    None => Value::Null,
                }
            }
            Self::Any(values) => values.get(row).cloned().unwrap_or(Value::Null),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Column<'a> {
    pub name: &'a str,
    pub data: ColumnData<'a>,
}

/// Columnar table (tag 10), used for dashboard `rows` and profile `frames`.
#[derive(Clone, Debug)]
pub struct Table<'a> {
    pub row_count: usize,
    pub columns: Vec<Column<'a>>,
}

impl<'a> Table<'a> {
    pub fn column(&self, name: &str) -> Option<&Column<'a>> {
        self.columns.iter().find(|c| c.name == name)
    }

    pub fn cell(&self, row: usize, name: &str) -> Option<Value<'a>> {
        if row >= self.row_count {
            return None;
        }
        Some(self.column(name)?.data.cell(row))
    }

    pub fn row_record(&self, row: usize) -> Value<'a> {
        Value::Record(
            self.columns
                .iter()
                .map(|col| (col.name, col.data.cell(row)))
                .collect(),
        )
    }
}

#[derive(Clone, Debug)]
pub enum Value<'a> {
    Null,
    Bool(bool),
    Num(f64),
    Int(i128),
    /// An unsigned 128-bit integer past `i128::MAX`.
    Wide(u128),
    Str(&'a str),
    List(Vec<Value<'a>>),
    Record(Vec<(&'a str, Value<'a>)>),
    Array(Array<'a>),
    Table(Table<'a>),
    Enum {
        name: Option<&'a str>,
        value: Box<Value<'a>>,
    },
    Map(Vec<(Value<'a>, Value<'a>)>),
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .at
            .checked_add(n)
            .filter(|&end| end <= self.bytes.len())
            .ok_or("the input ends early")?;
        let found = &self.bytes[self.at..end];
        self.at = end;
        Ok(found)
    }

    fn fixed<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.take(N)?
            .try_into()
            .map_err(|_| "the input ends early".to_owned())
    }

    fn count(&mut self) -> Result<usize> {
        Ok(u32::from_le_bytes(self.fixed()?) as usize)
    }

    fn str(&mut self) -> Result<&'a str> {
        let n = self.count()?;
        std::str::from_utf8(self.take(n)?).map_err(|e| e.to_string())
    }

    fn validity(&mut self, row_count: usize) -> Result<Option<&'a [u8]>> {
        match self.fixed::<1>()?[0] {
            0 => Ok(None),
            1 => Ok(Some(self.take(row_count.div_ceil(8))?)),
            tag => Err(format!("invalid validity tag {tag}")),
        }
    }

    fn table(&mut self, depth: usize) -> Result<Table<'a>> {
        let row_count = self.count()?;
        let col_count = self.count()?;
        let mut columns = Vec::with_capacity(col_count);
        for _ in 0..col_count {
            let name = self.str()?;
            let data = match self.fixed::<1>()?[0] {
                column_tag::NULLS => ColumnData::Nulls,
                column_tag::F64 => {
                    let valid = self.validity(row_count)?;
                    let bytes = self.take(row_count.checked_mul(8).ok_or("column overflow")?)?;
                    ColumnData::F64 { valid, bytes }
                }
                column_tag::I128 => {
                    let valid = self.validity(row_count)?;
                    let bytes = self.take(row_count.checked_mul(16).ok_or("column overflow")?)?;
                    ColumnData::I128 { valid, bytes }
                }
                column_tag::BOOL => {
                    let valid = self.validity(row_count)?;
                    let bits = self.take(row_count.div_ceil(8))?;
                    ColumnData::Bool { valid, bits }
                }
                column_tag::STR => {
                    let valid = self.validity(row_count)?;
                    let offset_bytes = (row_count + 1).checked_mul(4).ok_or("offset overflow")?;
                    let offsets = self.take(offset_bytes)?;
                    let total = u32::from_le_bytes(
                        offsets[row_count * 4..row_count * 4 + 4]
                            .try_into()
                            .map_err(|_| "the input ends early")?,
                    ) as usize;
                    let data = self.take(total)?;
                    ColumnData::Str {
                        valid,
                        offsets,
                        data,
                    }
                }
                column_tag::ANY => {
                    let mut values = Vec::with_capacity(row_count);
                    for _ in 0..row_count {
                        values.push(self.value(depth + 1)?);
                    }
                    ColumnData::Any(values)
                }
                kind => return Err(format!("unknown column kind {kind}")),
            };
            columns.push(Column { name, data });
        }
        Ok(Table { row_count, columns })
    }

    fn value(&mut self, depth: usize) -> Result<Value<'a>> {
        if depth > MAX_VALUE_DEPTH {
            return Err("the input nests too deep".to_owned());
        }
        Ok(match self.fixed::<1>()?[0] {
            value_tag::NULL => Value::Null,
            value_tag::FALSE => Value::Bool(false),
            value_tag::TRUE => Value::Bool(true),
            value_tag::NUM => Value::Num(f64::from_le_bytes(self.fixed()?)),
            value_tag::INT => Value::Int(i128::from_le_bytes(self.fixed()?)),
            value_tag::WIDE => Value::Wide(u128::from_le_bytes(self.fixed()?)),
            value_tag::STR => Value::Str(self.str()?),
            value_tag::LIST => {
                let n = self.count()?;
                Value::List(
                    (0..n)
                        .map(|_| self.value(depth + 1))
                        .collect::<Result<_>>()?,
                )
            }
            value_tag::RECORD => {
                let n = self.count()?;
                Value::Record(
                    (0..n)
                        .map(|_| Ok((self.str()?, self.value(depth + 1)?)))
                        .collect::<Result<_>>()?,
                )
            }
            value_tag::ARRAY => {
                let kind = Kind::from_tag(self.fixed::<1>()?[0]).ok_or("unknown array kind")?;
                let n = self.count()?;
                Value::Array(Array {
                    kind,
                    bytes: self.take(n)?,
                })
            }
            value_tag::TABLE => Value::Table(self.table(depth)?),
            value_tag::ENUM => {
                let name = match self.fixed::<1>()?[0] {
                    0 => None,
                    1 => Some(self.str()?),
                    tag => return Err(format!("invalid enum name tag {tag}")),
                };
                let value = Box::new(self.value(depth + 1)?);
                Value::Enum { name, value }
            }
            value_tag::MAP => {
                let n = self.count()?;
                let mut entries = Vec::with_capacity(n);
                for _ in 0..n {
                    entries.push((self.value(depth + 1)?, self.value(depth + 1)?));
                }
                Value::Map(entries)
            }
            tag => return Err(format!("unknown tag {tag}")),
        })
    }
}

impl<'a> Value<'a> {
    pub fn read(bytes: &'a [u8]) -> Result<Self> {
        Reader { bytes, at: 0 }.value(0)
    }

    /// A member that is there and not null.
    pub fn get(&self, name: &str) -> Option<&Value<'a>> {
        let Self::Record(members) = self else {
            return None;
        };
        members
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, v)| v)
            .filter(|v| !matches!(v, Value::Null))
    }

    pub fn member(&self, name: &str) -> Option<&Value<'a>> {
        if let Self::Record(members) = self {
            members.iter().find(|(key, _)| *key == name).map(|(_, v)| v)
        } else {
            None
        }
    }

    pub fn choice(&self, name: &str, words: &[&'static str]) -> Result<Option<&'static str>> {
        let Some(given) = self.get(name) else {
            return Ok(None);
        };
        if let Some(word) = words.iter().find(|word| given.as_str() == Some(word)) {
            return Ok(Some(word));
        }
        let (last, rest) = words.split_last().ok_or("no words")?;
        let rest = rest
            .iter()
            .map(|word| format!("\"{word}\""))
            .collect::<Vec<_>>()
            .join(", ");
        Err(format!(
            "`{name}` is {rest}{} or \"{last}\"",
            if words.len() > 2 { "," } else { "" }
        ))
    }

    pub fn one_each(
        &self,
        name: &str,
        n: usize,
        there_are: impl std::fmt::Display,
    ) -> Result<Option<Vec<Value<'a>>>> {
        let Some(given) = self.get(name) else {
            return Ok(None);
        };
        let items = given
            .items()
            .ok_or_else(|| format!("`{name}` must be a sequence, not {}", given.kind()))?;
        if items.len() == n {
            Ok(Some(items))
        } else {
            Err(format!("`{name}` holds {}, and {there_are}", items.len()))
        }
    }

    pub fn whole_in(
        &self,
        name: &str,
        range: std::ops::RangeInclusive<f64>,
        wrong: impl Into<String>,
    ) -> Result<Option<usize>> {
        self.get(name)
            .map(|v| {
                v.number()
                    .filter(|v| v.fract() == 0.0 && range.contains(v))
                    .map(|v| v as usize)
                    .ok_or_else(|| wrong.into())
            })
            .transpose()
    }

    pub fn num(&self, name: &str) -> Option<f64> {
        self.get(name)?.number()
    }
    pub fn str(&self, name: &str) -> Option<&'a str> {
        self.get(name)?.as_str()
    }
    pub fn flag(&self, name: &str) -> bool {
        matches!(self.get(name), Some(Value::Bool(true)))
    }
    pub fn list(&self, name: &str) -> &[Value<'a>] {
        if let Some(Self::List(items)) = self.get(name) {
            items
        } else {
            &[]
        }
    }

    pub fn number(&self) -> Option<f64> {
        match self {
            Self::Num(v) => Some(*v),
            Self::Int(v) => Some(*v as f64),
            Self::Wide(v) => Some(*v as f64),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&'a str> {
        if let Self::Str(s) = self {
            Some(s)
        } else {
            None
        }
    }

    pub fn items(&self) -> Option<Vec<Value<'a>>> {
        match self {
            Self::List(items) => Some(items.clone()),
            Self::Array(a) => Some((0..a.len()).map(|i| a.at(i)).collect()),
            Self::Table(t) => Some((0..t.row_count).map(|i| t.row_record(i)).collect()),
            _ => None,
        }
    }

    pub fn item(&self, i: usize) -> Option<Value<'a>> {
        match self {
            Self::List(items) => items.get(i).cloned(),
            Self::Array(a) if i < a.len() => Some(a.at(i)),
            Self::Table(t) if i < t.row_count => Some(t.row_record(i)),
            _ => None,
        }
    }

    pub fn count(&self) -> Option<usize> {
        match self {
            Self::List(items) => Some(items.len()),
            Self::Array(a) => Some(a.len()),
            Self::Table(t) => Some(t.row_count),
            _ => None,
        }
    }

    pub fn whole(&self) -> Option<i128> {
        match self {
            Self::Int(v) => Some(*v),
            Self::Num(v) if v.fract() == 0.0 && v.abs() < 9_007_199_254_740_992.0 => {
                Some(*v as i128)
            }
            _ => None,
        }
    }

    pub fn text(&self) -> String {
        match self {
            Self::Null => "null".to_owned(),
            Self::Bool(b) => b.to_string(),
            Self::Num(v) => num(*v),
            Self::Int(v) => v.to_string(),
            Self::Wide(v) => v.to_string(),
            Self::Str(s) => (*s).to_owned(),
            Self::List(items) => items
                .iter()
                .map(|v| {
                    if matches!(v, Self::Null) {
                        String::new()
                    } else {
                        v.text()
                    }
                })
                .collect::<Vec<_>>()
                .join(","),
            Self::Array(_) | Self::Table(_) => self
                .items()
                .map(|items| Self::List(items).text())
                .unwrap_or_default(),
            Self::Enum { name, value } => name.map_or_else(|| value.text(), str::to_owned),
            Self::Record(_) | Self::Map(_) => "[object Object]".to_owned(),
        }
    }

    pub fn exact(&self) -> String {
        match self {
            Self::Num(v) if *v == 0.0 && v.is_sign_negative() => "-0".to_owned(),
            _ => self.text(),
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::List(_) | Self::Array(_) | Self::Table(_) => "an array",
            Self::Record(_) => "a record",
            Self::Bool(_) => "a boolean",
            Self::Num(_) => "a number",
            Self::Int(_) | Self::Wide(_) => "a bigint",
            Self::Str(_) => "a string",
            Self::Enum { .. } => "an enum",
            Self::Map(_) => "a map",
        }
    }
}

pub fn numbers(who: &str, value: Option<&Value<'_>>, what: &str) -> Result<Vec<f64>> {
    match value {
        Some(Value::Array(a)) => Ok((0..a.len()).filter_map(|i| a.at(i).number()).collect()),
        Some(Value::List(items)) => items
            .iter()
            .enumerate()
            .map(|(i, v)| {
                v.number()
                    .ok_or_else(|| format!("{who} draws numbers, and `{what}[{i}]` is not one"))
            })
            .collect(),
        _ => Err(format!("`{what}` must be numbers")),
    }
}

pub fn exact(raw: &Value<'_>, i: usize, v: f64) -> String {
    match raw {
        Value::List(items) => {
            if let Some(whole @ (Value::Int(_) | Value::Wide(_))) = items.get(i) {
                return whole.text();
            }
        }
        Value::Array(a) if matches!(a.kind, Kind::U64 | Kind::I64) => return a.at(i).text(),
        Value::Array(a) if a.kind == Kind::F32 && v.is_finite() && v != 0.0 => {
            return num(format!("{:e}", v as f32).parse().unwrap_or(v));
        }
        _ => {}
    }
    if v == 0.0 && v.is_sign_negative() {
        "-0".to_owned()
    } else {
        num(v)
    }
}

pub fn entries<'a>(value: &Value<'a>) -> Option<Vec<(Value<'a>, Value<'a>)>> {
    match value {
        Value::Map(pairs) => Some(pairs.clone()),
        Value::Record(members) => Some(
            members
                .iter()
                .map(|(k, v)| (Value::Str(k), v.clone()))
                .collect(),
        ),
        Value::List(items) if !items.is_empty() => items
            .iter()
            .map(|item| match item {
                Value::List(pair) => <&[_; 2]>::try_from(pair.as_slice())
                    .ok()
                    .map(|[k, v]| (k.clone(), v.clone())),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

pub fn name_of(key: &Value<'_>) -> String {
    match key {
        Value::Enum { name: Some(n), .. } => (*n).to_owned(),
        Value::Enum { name: None, value } => value.text(),
        _ => key
            .as_str()
            .or_else(|| key.str("name"))
            .or_else(|| key.str("variant"))
            .map_or_else(|| key.text(), str::to_owned),
    }
}

#[derive(Clone, Debug)]
pub struct HostTheme {
    pub ink: Color,
    pub ink2: Color,
    pub ink3: Color,
    pub paper: Color,
    pub surface: Color,
    pub line: Color,
    pub accent: Color,
    pub changed: Color,
    pub good: Color,
    pub bad: Color,
    pub series: Vec<Color>,
    pub heat: Vec<Color>,
}

impl HostTheme {
    fn read(value: &Value<'_>) -> Result<Self> {
        let one = |name: &str| {
            value
                .str(name)
                .and_then(Color::parse)
                .ok_or_else(|| format!("no color `{name}`"))
        };
        let many = |name: &str| {
            value
                .list(name)
                .iter()
                .map(|v| {
                    v.as_str()
                        .and_then(Color::parse)
                        .ok_or_else(|| format!("no colors `{name}`"))
                })
                .collect::<Result<Vec<_>>>()
        };
        Ok(Self {
            ink: one("ink")?,
            ink2: one("ink2")?,
            ink3: one("ink3")?,
            paper: one("paper")?,
            surface: one("surface")?,
            line: one("line")?,
            accent: one("accent")?,
            changed: one("changed")?,
            good: one("good")?,
            bad: one("bad")?,
            series: many("series")?,
            heat: many("heat")?,
        })
    }
}

pub struct HostContext<'a> {
    pub previous: Option<Value<'a>>,
    pub width: f64,
    pub height: f64,
    pub dark: bool,
    pub theme: HostTheme,
    pub zones: Zones<'a>,
    paths: Value<'a>,
    path_offsets: Value<'a>,
}

impl<'a> HostContext<'a> {
    pub fn read(value: &Value<'a>) -> Result<Self> {
        Ok(Self {
            previous: value.get("previous").cloned(),
            width: value.num("width").ok_or("no width")?,
            height: value.num("height").unwrap_or(240.0),
            dark: value.str("theme") == Some("dark"),
            theme: HostTheme::read(value.get("palette").ok_or("no palette")?)?,
            zones: Zones::read(value.list("zones")),
            paths: value.get("paths").cloned().unwrap_or(Value::Null),
            path_offsets: value.get("path_offsets").cloned().unwrap_or(Value::Null),
        })
    }

    pub fn path(&self, input: &str) -> Option<&'a str> {
        self.paths.str(input)
    }

    pub fn path_offset(&self, input: &str) -> usize {
        self.path_offsets
            .get(input)
            .and_then(Value::whole)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(0)
    }
}

pub enum Total {
    Whole(i128),
    Float(f64),
}

impl Total {
    pub fn of<'v, 'a: 'v>(parts: impl Iterator<Item = &'v Value<'a>> + Clone) -> Self {
        parts
            .clone()
            .map(Value::whole)
            .try_fold(0i128, |all, v| all.checked_add(v?))
            .map_or_else(
                || Self::Float(parts.filter_map(Value::number).sum()),
                Self::Whole,
            )
    }

    pub fn number(&self) -> f64 {
        match self {
            Self::Whole(v) => *v as f64,
            Self::Float(v) => *v,
        }
    }
}

impl std::fmt::Display for Total {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Whole(v) => write!(f, "{v}"),
            Self::Float(v) => f.write_str(&num(*v)),
        }
    }
}
