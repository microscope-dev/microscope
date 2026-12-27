//! Decoders and formatters for `NumPy` scalar objects, `numpy.dtype`,
//! IEEE `float16`, complex numbers, and `datetime64`/`timedelta64` values.

use std::sync::Arc;

use super::objects::{Head, Problem, malformed};
use super::text;
use super::values::{Summary, Values, note};
use crate::layout::Field;
use microscope_core::VirtualAddress;
use microscope_runtimes::runtime_model::InterpretedKind;

const DTYPE_KIND: u64 = 8;
const DTYPE_BYTE_ORDER: u64 = 10;
const DTYPE_TYPE_NUMBER: u64 = 12;
const DTYPE_V1_ELSIZE: u64 = 16;
const DTYPE_V1_C_METADATA: u64 = 64;
const DTYPE_V1_MIN_SIZE: u64 = 72;
const DTYPE_V2_ELSIZE: u64 = 24;
const DTYPE_V2_C_METADATA: u64 = 96;
const DTYPE_V2_MIN_SIZE: u64 = 104;
const DATETIME_META_OFFSET: u64 = 32;

const MAX_SCALAR_TEXT: u64 = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScalarKind {
    Bool,
    Int8,
    Int16,
    Int32,
    Int64,
    Uint8,
    Uint16,
    Uint32,
    Uint64,
    Float16,
    Float32,
    Float64,
    Complex64,
    Complex128,
    Str,
    Bytes,
    DateTime64,
    TimeDelta64,
    DType,
}

impl ScalarKind {
    pub(super) fn named(module: Option<&str>, name: &str) -> Option<Self> {
        if module == Some("numpy.dtypes") || (module == Some("numpy") && name == "dtype") {
            return Some(Self::DType);
        }
        if module != Some("numpy") {
            return None;
        }
        Some(match name {
            "bool" | "bool_" => Self::Bool,
            "int8" | "byte" => Self::Int8,
            "int16" | "short" => Self::Int16,
            "int32" | "intc" => Self::Int32,
            "int64" | "int_" | "longlong" | "intp" => Self::Int64,
            "uint8" | "ubyte" => Self::Uint8,
            "uint16" | "ushort" => Self::Uint16,
            "uint32" | "uintc" => Self::Uint32,
            "uint64" | "uint" | "ulonglong" | "uintp" => Self::Uint64,
            "float16" | "half" => Self::Float16,
            "float32" | "single" => Self::Float32,
            "float64" | "double" | "float_" => Self::Float64,
            "complex64" | "csingle" => Self::Complex64,
            "complex128" | "cdouble" | "complex_" => Self::Complex128,
            "str_" => Self::Str,
            "bytes_" => Self::Bytes,
            "datetime64" => Self::DateTime64,
            "timedelta64" => Self::TimeDelta64,
            _ => return None,
        })
    }

    pub(super) const fn min_payload_bytes(self) -> u64 {
        match self {
            Self::Bool | Self::Int8 | Self::Uint8 => 1,
            Self::Int16 | Self::Uint16 | Self::Float16 => 2,
            Self::Int32 | Self::Uint32 | Self::Float32 => 4,
            Self::Int64 | Self::Uint64 | Self::Float64 | Self::Complex64 => 8,
            Self::Complex128 | Self::DateTime64 | Self::TimeDelta64 => 16,
            Self::Str | Self::Bytes => 0,
            Self::DType => DTYPE_V1_MIN_SIZE,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) enum Scalar {
    Bool(bool),
    Signed(i64),
    Unsigned(u64),
    Float16(u16),
    Float32(f32),
    Float64(f64),
    Complex64(f32, f32),
    Complex128(f64, f64),
    Str {
        points: Vec<u32>,
        length: u64,
    },
    Bytes {
        contents: Vec<u8>,
        length: u64,
    },
    DateTime {
        value: i64,
        unit: i32,
        num: i32,
    },
    TimeDelta {
        value: i64,
        unit: i32,
        num: i32,
    },
    DType {
        name: Arc<str>,
        itemsize: u64,
        kind: char,
    },
}

#[derive(Debug, Clone)]
pub(super) struct DtypeMeta {
    pub(super) type_num: i32,
    pub(super) order: u8,
    pub(super) kind: u8,
    pub(super) elsize: u64,
    pub(super) dt_unit: Option<(i32, i32)>,
}

pub(super) fn read_dtype_meta(
    values: &Values<'_, '_>,
    dtype: VirtualAddress,
) -> Result<DtypeMeta, Problem> {
    let reader = &values.reader;
    let header = reader.offset(Field::ObjectSize)?;
    let bad = || malformed(dtype, "numpy.dtype");
    let dtype_ty = VirtualAddress::new(reader.field_word(dtype, Field::ObjectType)?);
    let basicsize = if dtype_ty.get() == 0 {
        0
    } else {
        reader.field_word(dtype_ty, Field::TypeBasicsize)?
    };

    let head_bytes = reader.bytes(dtype.wrapping_add(header + DTYPE_KIND), 8)?;
    let kind = head_bytes.first().copied().ok_or_else(bad)?;
    let order = head_bytes
        .get(usize::try_from(DTYPE_BYTE_ORDER - DTYPE_KIND).unwrap_or(usize::MAX))
        .copied()
        .ok_or_else(bad)?;
    let num_at = usize::try_from(DTYPE_TYPE_NUMBER - DTYPE_KIND).unwrap_or(usize::MAX);
    let type_num = head_bytes
        .get(num_at..num_at + 4)
        .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
        .map(i32::from_le_bytes)
        .ok_or_else(bad)?;

    let is_v2 = basicsize >= header.saturating_add(DTYPE_V2_MIN_SIZE);
    let elsize = if is_v2 {
        let raw = reader.bytes(dtype.wrapping_add(header + DTYPE_V2_ELSIZE), 8)?;
        let signed = i64::from_le_bytes(raw.try_into().map_err(|_| bad())?);
        u64::try_from(signed).unwrap_or(0)
    } else if basicsize >= header.saturating_add(DTYPE_V1_MIN_SIZE) {
        let raw = reader.bytes(dtype.wrapping_add(header + DTYPE_V1_ELSIZE), 4)?;
        let signed = i32::from_le_bytes(raw.try_into().map_err(|_| bad())?);
        u64::try_from(signed).unwrap_or(0)
    } else {
        0
    };

    let dt_unit = if matches!(type_num, 21 | 22) {
        let c_meta_offset = if is_v2 {
            Some(DTYPE_V2_C_METADATA)
        } else if basicsize >= header.saturating_add(DTYPE_V1_MIN_SIZE) {
            Some(DTYPE_V1_C_METADATA)
        } else {
            None
        };
        if let Some(offset) = c_meta_offset {
            let ptr = reader.word(dtype.wrapping_add(header + offset))?;
            if ptr != 0 {
                let raw = reader.bytes(
                    VirtualAddress::new(ptr).wrapping_add(DATETIME_META_OFFSET),
                    8,
                )?;
                let (base_bytes, num_bytes) = raw.split_at(4);
                let base = i32::from_le_bytes(base_bytes.try_into().map_err(|_| bad())?);
                let num = i32::from_le_bytes(num_bytes.try_into().map_err(|_| bad())?);
                Some((base, num))
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    Ok(DtypeMeta {
        type_num,
        order,
        kind,
        elsize,
        dt_unit,
    })
}

pub(super) fn dtype_display_name(meta: &DtypeMeta) -> String {
    let base = match meta.type_num {
        0 => "bool",
        1 => "int8",
        2 => "uint8",
        3 => "int16",
        4 => "uint16",
        5 => "int32",
        6 => "uint32",
        7 | 9 => "int64",
        8 | 10 => "uint64",
        11 => "float32",
        12 => "float64",
        13 => "longdouble",
        14 => "complex64",
        15 => "complex128",
        16 => "clongdouble",
        17 => "object",
        18 => {
            return format!("|S{}", meta.elsize);
        }
        19 => {
            let prefix = if meta.order == b'>' { '>' } else { '<' };
            return format!("{prefix}U{}", meta.elsize / 4);
        }
        20 => return format!("|V{}", meta.elsize),
        21 => return format_datetime_dtype("datetime64", meta.dt_unit),
        22 => return format_datetime_dtype("timedelta64", meta.dt_unit),
        23 => "float16",
        other => return format!("dtype({other})"),
    };
    if meta.order == b'>' {
        format!("{base} (big-endian)")
    } else {
        base.to_owned()
    }
}

fn format_datetime_dtype(prefix: &str, dt_unit: Option<(i32, i32)>) -> String {
    let Some((unit, num)) = dt_unit else {
        return prefix.to_owned();
    };
    let Some(code) = datetime_unit_code(unit) else {
        return prefix.to_owned();
    };
    if code.is_empty() {
        prefix.to_owned()
    } else if num > 1 {
        format!("{prefix}[{num}{code}]")
    } else {
        format!("{prefix}[{code}]")
    }
}

fn read_scalar_bytes<const N: usize>(
    head: &Head<'_, '_>,
    at: VirtualAddress,
) -> Result<[u8; N], Problem> {
    head.bytes(at, N as u64)?
        .try_into()
        .map_err(|_| malformed(head.address(), "numpy scalar"))
}

fn read_datetime_scalar(
    head: &Head<'_, '_>,
    at: VirtualAddress,
) -> Result<(i64, i32, i32), Problem> {
    let bytes = read_scalar_bytes::<16>(head, at)?;
    let value = i64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    let unit = i32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    let num = i32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    Ok((value, unit, num))
}

pub(super) fn read_scalar(
    values: &Values<'_, '_>,
    head: &Head<'_, '_>,
    kind: ScalarKind,
) -> Result<Scalar, Problem> {
    let address = head.address();
    let header = values.reader.offset(Field::ObjectSize)?;
    let bad = || malformed(address, "numpy scalar");
    let at = address.wrapping_add(header);

    Ok(match kind {
        ScalarKind::Bool => Scalar::Bool(read_scalar_bytes::<1>(head, at)?[0] != 0),
        ScalarKind::Int8 => Scalar::Signed(i64::from(
            read_scalar_bytes::<1>(head, at)?[0].cast_signed(),
        )),
        ScalarKind::Int16 => Scalar::Signed(i64::from(i16::from_le_bytes(read_scalar_bytes::<2>(
            head, at,
        )?))),
        ScalarKind::Int32 => Scalar::Signed(i64::from(i32::from_le_bytes(read_scalar_bytes::<4>(
            head, at,
        )?))),
        ScalarKind::Int64 => Scalar::Signed(i64::from_le_bytes(read_scalar_bytes::<8>(head, at)?)),
        ScalarKind::Uint8 => Scalar::Unsigned(u64::from(read_scalar_bytes::<1>(head, at)?[0])),
        ScalarKind::Uint16 => Scalar::Unsigned(u64::from(u16::from_le_bytes(read_scalar_bytes::<
            2,
        >(head, at)?))),
        ScalarKind::Uint32 => Scalar::Unsigned(u64::from(u32::from_le_bytes(read_scalar_bytes::<
            4,
        >(head, at)?))),
        ScalarKind::Uint64 => {
            Scalar::Unsigned(u64::from_le_bytes(read_scalar_bytes::<8>(head, at)?))
        }
        ScalarKind::Float16 => {
            Scalar::Float16(u16::from_le_bytes(read_scalar_bytes::<2>(head, at)?))
        }
        ScalarKind::Float32 => {
            Scalar::Float32(f32::from_le_bytes(read_scalar_bytes::<4>(head, at)?))
        }
        ScalarKind::Float64 => {
            Scalar::Float64(f64::from_le_bytes(read_scalar_bytes::<8>(head, at)?))
        }
        ScalarKind::Complex64 => {
            let b = read_scalar_bytes::<8>(head, at)?;
            Scalar::Complex64(
                f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                f32::from_le_bytes([b[4], b[5], b[6], b[7]]),
            )
        }
        ScalarKind::Complex128 => {
            let b = read_scalar_bytes::<16>(head, at)?;
            Scalar::Complex128(
                f64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
                f64::from_le_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]),
            )
        }
        ScalarKind::Str => {
            let (points, length) = head.code_points(MAX_SCALAR_TEXT)?;
            Scalar::Str { points, length }
        }
        ScalarKind::Bytes => {
            let length = u64::try_from(head.field_word(Field::BytesSize)?.cast_signed())
                .map_err(|_| bad())?;
            let contents = head.field_bytes(Field::BytesData, length.min(MAX_SCALAR_TEXT))?;
            Scalar::Bytes { contents, length }
        }
        ScalarKind::DateTime64 => {
            let (value, unit, num) = read_datetime_scalar(head, at)?;
            Scalar::DateTime { value, unit, num }
        }
        ScalarKind::TimeDelta64 => {
            let (value, unit, num) = read_datetime_scalar(head, at)?;
            Scalar::TimeDelta { value, unit, num }
        }
        ScalarKind::DType => {
            let meta = read_dtype_meta(values, address)?;
            let name = dtype_display_name(&meta);
            Scalar::DType {
                name: name.into(),
                itemsize: meta.elsize,
                kind: char::from(meta.kind),
            }
        }
    })
}

pub(super) fn scalar_kind(scalar: &Scalar) -> InterpretedKind {
    match scalar {
        Scalar::Bool(v) => InterpretedKind::Bool(*v),
        Scalar::Signed(v) => InterpretedKind::Int(Some(i128::from(*v))),
        Scalar::Unsigned(v) => InterpretedKind::Int(Some(i128::from(*v))),
        Scalar::Float16(bits) => InterpretedKind::Float(f16_to_f64(*bits)),
        Scalar::Float32(v) => InterpretedKind::Float(f64::from(*v)),
        Scalar::Float64(v) => InterpretedKind::Float(*v),
        Scalar::Str { .. } => InterpretedKind::Text,
        Scalar::Bytes { .. } => InterpretedKind::Bytes,
        Scalar::Complex64(..)
        | Scalar::Complex128(..)
        | Scalar::DateTime { .. }
        | Scalar::TimeDelta { .. }
        | Scalar::DType { .. } => InterpretedKind::Other,
    }
}

pub(super) fn scalar_text(scalar: &Scalar, summary: &mut Summary) -> String {
    match scalar {
        Scalar::Bool(true) => "True".to_owned(),
        Scalar::Bool(false) => "False".to_owned(),
        Scalar::Signed(v) => v.to_string(),
        Scalar::Unsigned(v) => v.to_string(),
        Scalar::Float16(bits) => text::float(f16_to_f64(*bits)),
        Scalar::Float32(v) => text::float32(*v),
        Scalar::Float64(v) => text::float(*v),
        Scalar::Complex64(r, i) => format_complex(f64::from(*r), f64::from(*i)),
        Scalar::Complex128(r, i) => format_complex(*r, *i),
        Scalar::Str { points, length } => {
            let mut out = text::string(points);
            if *length > points.len() as u64 {
                note(
                    summary,
                    format!("a str shows {} of its {length} characters", points.len()),
                );
                out.push_str("...");
            }
            out
        }
        Scalar::Bytes { contents, length } => {
            let mut out = text::bytes(contents);
            if *length > contents.len() as u64 {
                note(
                    summary,
                    format!("a bytes shows {} of its {length} bytes", contents.len()),
                );
                out.push_str("...");
            }
            out
        }
        Scalar::DateTime { value, unit, num } => format_datetime64(*value, *unit, *num),
        Scalar::TimeDelta { value, unit, num } => format_timedelta64(*value, *unit, *num),
        Scalar::DType { name, .. } => format!("dtype('{name}')"),
    }
}

pub(super) fn f16_to_f64(bits: u16) -> f64 {
    let sign = u64::from((bits >> 15) & 1);
    let exp = u64::from((bits >> 10) & 0x1f);
    let frac = u64::from(bits & 0x3ff);
    if exp == 0 {
        if frac == 0 {
            return f64::from_bits(sign << 63);
        }
        // Subnormal: (-1)^sign * frac * 2^-24 (frac < 1024 fits in u16/f64 exactly).
        let magnitude = f64::from(bits & 0x3ff) * 2.0_f64.powi(-24);
        return if sign != 0 { -magnitude } else { magnitude };
    }
    if exp == 31 {
        if frac == 0 {
            return if sign != 0 {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            };
        }
        return f64::NAN;
    }
    let f64_bits = (sign << 63) | ((exp + 1008) << 52) | (frac << 42);
    f64::from_bits(f64_bits)
}

pub(super) fn format_complex(real: f64, imag: f64) -> String {
    let component = |v: f64| -> String {
        let s = text::float(v);
        if let Some(whole) = s.strip_suffix(".0")
            && !whole.contains(['e', 'E'])
        {
            return whole.to_owned();
        }
        s
    };

    if real == 0.0 && !real.is_sign_negative() {
        format!("{}j", component(imag))
    } else {
        let r = component(real);
        let i = component(imag);
        let sign = if i.starts_with('-') { "" } else { "+" };
        format!("({r}{sign}{i}j)")
    }
}

pub(super) const fn datetime_unit_code(unit: i32) -> Option<&'static str> {
    Some(match unit {
        0 => "Y",
        1 => "M",
        2 => "W",
        4 => "D",
        5 => "h",
        6 => "m",
        7 => "s",
        8 => "ms",
        9 => "us",
        10 => "ns",
        11 => "ps",
        12 => "fs",
        13 => "as",
        14 => "",
        _ => return None,
    })
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch.saturating_add(719_468);
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097).cast_unsigned();
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (
        year,
        u32::try_from(m).unwrap_or(1),
        u32::try_from(d).unwrap_or(1),
    )
}

fn split_subday(total: i128, per_day: i128) -> (i64, u64) {
    let days = total.div_euclid(per_day);
    let rem = total.rem_euclid(per_day);
    (
        i64::try_from(days).unwrap_or(0),
        u64::try_from(rem).unwrap_or(0),
    )
}

pub(super) fn format_datetime64(value: i64, unit: i32, num: i32) -> String {
    if value == i64::MIN {
        return "NaT".to_owned();
    }
    let scaled = i128::from(value).saturating_mul(i128::from(num.max(1)));
    match unit {
        0 => format!("{:04}", 1970_i128.saturating_add(scaled)),
        1 => {
            let total = 1970_i128 * 12 + scaled;
            let year = total.div_euclid(12);
            let month = total.rem_euclid(12) + 1;
            format!("{year:04}-{month:02}")
        }
        2 => {
            let days = i64::try_from(scaled.saturating_mul(7)).unwrap_or(0);
            let (y, m, d) = civil_from_days(days);
            format!("{y:04}-{m:02}-{d:02}")
        }
        4 => {
            let days = i64::try_from(scaled).unwrap_or(0);
            let (y, m, d) = civil_from_days(days);
            format!("{y:04}-{m:02}-{d:02}")
        }
        5 => {
            let (days, rem) = split_subday(scaled, 24);
            let (y, m, d) = civil_from_days(days);
            format!("{y:04}-{m:02}-{d:02}T{rem:02}")
        }
        6 => {
            let (days, rem) = split_subday(scaled, 24 * 60);
            let (y, m, d) = civil_from_days(days);
            let (hh, mm) = (rem / 60, rem % 60);
            format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}")
        }
        7 => {
            let (days, rem) = split_subday(scaled, 86_400);
            let (y, m, d) = civil_from_days(days);
            let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);
            format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}")
        }
        8..=10 => {
            let (sub_per_sec, width): (u64, usize) = match unit {
                8 => (1_000, 3),
                9 => (1_000_000, 6),
                _ => (1_000_000_000, 9),
            };
            let (days, rem) = split_subday(scaled, 86_400 * i128::from(sub_per_sec));
            let (y, m, d) = civil_from_days(days);
            let secs = rem / sub_per_sec;
            let frac = rem % sub_per_sec;
            let (hh, mm, ss) = (secs / 3600, (secs % 3600) / 60, secs % 60);
            format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}.{frac:0width$}")
        }
        _ => match datetime_unit_code(unit) {
            Some(code) if !code.is_empty() => format!("{scaled} {code}"),
            _ => scaled.to_string(),
        },
    }
}

pub(super) fn format_timedelta64(value: i64, unit: i32, num: i32) -> String {
    if value == i64::MIN {
        return "NaT".to_owned();
    }
    let scaled = i128::from(value).saturating_mul(i128::from(num.max(1)));
    let label = match unit {
        0 => "years",
        1 => "months",
        2 => "weeks",
        4 => "days",
        5 => "hours",
        6 => "minutes",
        7 => "seconds",
        8 => "milliseconds",
        9 => "microseconds",
        10 => "nanoseconds",
        11 => "picoseconds",
        12 => "femtoseconds",
        13 => "attoseconds",
        _ => return scaled.to_string(),
    };
    format!("{scaled} {label}")
}
