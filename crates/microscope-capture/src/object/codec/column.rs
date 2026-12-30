use super::encodings::{
    decode_binned_2b, decode_dict_u64_budgeted, decode_nonzero_u64, read_varint, zigzag_decode,
};
use super::{Coding, DecodeBudget};
use crate::object::{MAX_TOTAL_ROWS, ObjectError};

trait ColumnInt: Copy {
    fn from_u64(value: u64) -> Result<Self, ObjectError>;

    fn convert_vec(values: Vec<u64>) -> Result<Vec<Self>, ObjectError> {
        values.into_iter().map(Self::from_u64).collect()
    }
}

impl ColumnInt for u64 {
    #[inline]
    fn from_u64(value: u64) -> Result<Self, ObjectError> {
        Ok(value)
    }

    #[inline]
    fn convert_vec(values: Vec<u64>) -> Result<Vec<Self>, ObjectError> {
        Ok(values)
    }
}

impl ColumnInt for u32 {
    #[inline]
    fn from_u64(value: u64) -> Result<Self, ObjectError> {
        Self::try_from(value).map_err(|_| ObjectError::Layout("column value exceeds u32".into()))
    }
}

impl ColumnInt for u8 {
    #[inline]
    fn from_u64(value: u64) -> Result<Self, ObjectError> {
        Self::try_from(value).map_err(|_| ObjectError::Layout("column value exceeds u8".into()))
    }
}

#[inline]
#[expect(
    clippy::cast_possible_truncation,
    reason = "binned-2b masked low bits fit in u64"
)]
fn decode_binned_2b_step(
    cls: u8,
    mantissa: &[u8],
    at: &mut usize,
    acc: &mut u128,
    bits: &mut u32,
) -> Result<u64, ObjectError> {
    if cls < 4 {
        return Ok(u64::from(cls));
    }
    let width = u32::from(cls >> 2) + 2;
    if !(3..=64).contains(&width) {
        return Err(ObjectError::Layout(format!(
            "invalid binned-2b bit width {width}"
        )));
    }
    let top2 = u64::from(cls & 0x3);
    let rem = width - 3;
    let low = if rem == 0 {
        0_u64
    } else {
        if *bits < rem {
            if let Some(chunk) = mantissa.get(*at..*at + 8)
                && *bits <= 64
            {
                let word = u64::from_le_bytes([
                    chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
                ]);
                *acc |= u128::from(word) << *bits;
                *bits += 64;
                *at += 8;
            } else {
                while *bits < rem {
                    let byte = *mantissa.get(*at).ok_or(ObjectError::Truncated)?;
                    *at += 1;
                    *acc |= u128::from(byte) << *bits;
                    *bits += 8;
                }
            }
        }
        let mask = (1_u64 << rem) - 1;
        let val = (*acc as u64) & mask;
        *acc >>= rem;
        *bits -= rem;
        val
    };
    Ok(((4_u64 | top2) << rem) | low)
}

#[derive(Debug, Clone, Copy)]
pub struct DecodedColumn<'a> {
    pub coding: Coding,
    pub key_col: u8,
    pub constant_val: u64,
    pub data: &'a [u8],
    pub bypass: &'a [u8],
}

impl<'a> DecodedColumn<'a> {
    fn decode_int<T: ColumnInt>(
        &self,
        count: usize,
        apply_delta: bool,
        budget: Option<&DecodeBudget>,
        label: &'static str,
    ) -> Result<Vec<T>, ObjectError> {
        if count > MAX_TOTAL_ROWS {
            return Err(ObjectError::Limit("row count exceeds limit"));
        }
        if let Some(b) = budget {
            b.take(count.saturating_mul(size_of::<T>()))?;
        }
        match self.coding {
            Coding::Constant => Ok(vec![T::from_u64(self.constant_val)?; count]),
            Coding::VarintPlain | Coding::VarintDeltaByKey | Coding::VarintRelative => {
                self.decode_plain_varints(count)
            }
            Coding::VarintDelta if !apply_delta => self.decode_plain_varints(count),
            Coding::VarintDelta => {
                if count > self.data.len() {
                    return Err(ObjectError::Truncated);
                }
                let mut out = Vec::with_capacity(count);
                let mut at = 0;
                let mut prev = 0_u64;
                for _ in 0..count {
                    let raw = read_varint(self.data, &mut at)?;
                    prev = prev.wrapping_add(zigzag_decode(raw).cast_unsigned());
                    out.push(T::from_u64(prev)?);
                }
                if at != self.data.len() {
                    return Err(ObjectError::Layout(
                        "trailing bytes in varint column".into(),
                    ));
                }
                Ok(out)
            }
            Coding::DictVarint => {
                T::convert_vec(decode_dict_u64_budgeted(self.data, count, budget)?)
            }
            Coding::Binned2b => T::convert_vec(decode_binned_2b(self.data, self.bypass, count)?),
            Coding::NonZeroBitmap => T::convert_vec(decode_nonzero_u64(self.data, count)?),
            _ => Err(ObjectError::Layout(format!(
                "unexpected coding {:?} for {label} column",
                self.coding
            ))),
        }
    }

    fn decode_plain_varints<T: ColumnInt>(&self, count: usize) -> Result<Vec<T>, ObjectError> {
        if count > self.data.len() {
            return Err(ObjectError::Truncated);
        }
        let mut out = Vec::with_capacity(count);
        let mut at = 0;
        for _ in 0..count {
            out.push(T::from_u64(read_varint(self.data, &mut at)?)?);
        }
        if at != self.data.len() {
            return Err(ObjectError::Layout(
                "trailing bytes in varint column".into(),
            ));
        }
        Ok(out)
    }

    pub fn decode_u64(
        &self,
        count: usize,
        budget: Option<&DecodeBudget>,
    ) -> Result<Vec<u64>, ObjectError> {
        self.decode_int(count, true, budget, "u64")
    }

    pub fn decode_raw_u64(
        &self,
        count: usize,
        budget: Option<&DecodeBudget>,
    ) -> Result<Vec<u64>, ObjectError> {
        self.decode_int(count, false, budget, "raw u64")
    }

    pub fn decode_u32(
        &self,
        count: usize,
        budget: Option<&DecodeBudget>,
    ) -> Result<Vec<u32>, ObjectError> {
        self.decode_int(count, true, budget, "u32")
    }

    pub fn decode_u8(
        &self,
        count: usize,
        budget: Option<&DecodeBudget>,
    ) -> Result<Vec<u8>, ObjectError> {
        self.decode_int(count, true, budget, "u8")
    }

    /// Creates a zero-allocation streaming cursor over this column's `u64` values.
    ///
    /// When `apply_delta` is true, `Coding::VarintDelta` is delta-decoded on the fly;
    /// when false, raw encoded integers are yielded (used for time columns whose delta
    /// anchor is `SectionReader::base_time`).
    #[expect(
        clippy::too_many_lines,
        reason = "initializes streaming column cursor for every supported Coding variant"
    )]
    pub fn cursor(self, count: usize, apply_delta: bool) -> Result<ColumnCursor<'a>, ObjectError> {
        if count > MAX_TOTAL_ROWS {
            return Err(ObjectError::Limit("row count exceeds limit"));
        }
        match self.coding {
            Coding::Constant => Ok(ColumnCursor::Constant {
                value: self.constant_val,
                remaining: count,
            }),
            Coding::VarintPlain | Coding::VarintDeltaByKey | Coding::VarintRelative => {
                if count > self.data.len() {
                    return Err(ObjectError::Truncated);
                }
                Ok(ColumnCursor::VarintPlain {
                    data: self.data,
                    at: 0,
                    remaining: count,
                })
            }
            Coding::VarintDelta => {
                if count > self.data.len() {
                    return Err(ObjectError::Truncated);
                }
                if apply_delta {
                    Ok(ColumnCursor::VarintDelta {
                        data: self.data,
                        at: 0,
                        prev: 0,
                        remaining: count,
                    })
                } else {
                    Ok(ColumnCursor::VarintPlain {
                        data: self.data,
                        at: 0,
                        remaining: count,
                    })
                }
            }
            Coding::DictVarint => {
                let mut at = 0_usize;
                let dict_len = usize::try_from(read_varint(self.data, &mut at)?)
                    .map_err(|_| ObjectError::Limit("dictionary size overflow"))?;
                if dict_len > MAX_TOTAL_ROWS {
                    return Err(ObjectError::Limit("dictionary exceeds limit"));
                }
                if dict_len > self.data.len().saturating_sub(at) {
                    return Err(ObjectError::Truncated);
                }
                let mut dict = Vec::with_capacity(dict_len);
                for _ in 0..dict_len {
                    dict.push(read_varint(self.data, &mut at)?);
                }
                if count > self.data.len().saturating_sub(at) {
                    return Err(ObjectError::Truncated);
                }
                Ok(ColumnCursor::DictVarint {
                    dict,
                    data: self.data,
                    at,
                    remaining: count,
                })
            }
            Coding::Binned2b => {
                if self.data.len() != count {
                    return Err(ObjectError::Layout(
                        "binned-2b class stream length disagrees with row count".into(),
                    ));
                }
                Ok(ColumnCursor::Binned2b {
                    classes: self.data,
                    mantissa: self.bypass,
                    idx: 0,
                    at: 0,
                    acc: 0,
                    bits: 0,
                })
            }
            Coding::NonZeroBitmap => {
                let bitmap_len = count.div_ceil(8);
                if self.data.len() < bitmap_len {
                    return Err(ObjectError::Truncated);
                }
                let bitmap = &self.data[..bitmap_len];
                let rem = count & 7;
                if rem != 0
                    && let Some(&last) = bitmap.last()
                    && (last >> rem) != 0
                {
                    return Err(ObjectError::Layout(
                        "non-zero padding bits in nonzero bitmap".into(),
                    ));
                }
                let set_bits: usize = bitmap.iter().map(|b| b.count_ones() as usize).sum();
                if set_bits > self.data.len().saturating_sub(bitmap_len) {
                    return Err(ObjectError::Truncated);
                }
                Ok(ColumnCursor::NonZeroBitmap {
                    bitmap,
                    data: self.data,
                    at: bitmap_len,
                    idx: 0,
                    count,
                })
            }
            _ => Err(ObjectError::Layout(format!(
                "unexpected coding {:?} for streaming u64 column",
                self.coding
            ))),
        }
    }
}

pub enum ColumnCursor<'a> {
    Constant {
        value: u64,
        remaining: usize,
    },
    VarintPlain {
        data: &'a [u8],
        at: usize,
        remaining: usize,
    },
    VarintDelta {
        data: &'a [u8],
        at: usize,
        prev: u64,
        remaining: usize,
    },
    DictVarint {
        dict: Vec<u64>,
        data: &'a [u8],
        at: usize,
        remaining: usize,
    },
    Binned2b {
        classes: &'a [u8],
        mantissa: &'a [u8],
        idx: usize,
        at: usize,
        acc: u128,
        bits: u32,
    },
    NonZeroBitmap {
        bitmap: &'a [u8],
        data: &'a [u8],
        at: usize,
        idx: usize,
        count: usize,
    },
}

impl ColumnCursor<'_> {
    #[inline]
    pub fn next_u64(&mut self) -> Result<u64, ObjectError> {
        match self {
            Self::Constant { value, remaining } => {
                *remaining = remaining.saturating_sub(1);
                Ok(*value)
            }
            Self::VarintPlain {
                data,
                at,
                remaining,
            } => {
                *remaining = remaining.saturating_sub(1);
                read_varint(data, at)
            }
            Self::VarintDelta {
                data,
                at,
                prev,
                remaining,
            } => {
                *remaining = remaining.saturating_sub(1);
                let raw = read_varint(data, at)?;
                let value = (*prev).wrapping_add(zigzag_decode(raw).cast_unsigned());
                *prev = value;
                Ok(value)
            }
            Self::DictVarint {
                dict,
                data,
                at,
                remaining,
            } => {
                *remaining = remaining.saturating_sub(1);
                let idx = usize::try_from(read_varint(data, at)?)
                    .map_err(|_| ObjectError::Layout("dictionary index overflow".into()))?;
                dict.get(idx)
                    .copied()
                    .ok_or_else(|| ObjectError::Layout("dictionary index out of bounds".into()))
            }
            Self::Binned2b {
                classes,
                mantissa,
                idx,
                at,
                acc,
                bits,
            } => {
                let cls = *classes.get(*idx).ok_or(ObjectError::Truncated)?;
                *idx += 1;
                decode_binned_2b_step(cls, mantissa, at, acc, bits)
            }
            Self::NonZeroBitmap {
                bitmap,
                data,
                at,
                idx,
                count,
            } => {
                let i = *idx;
                if i >= *count {
                    return Err(ObjectError::Truncated);
                }
                *idx = i + 1;
                let byte = bitmap.get(i >> 3).copied().unwrap_or(0);
                if (byte >> (i & 7)) & 1 != 0 {
                    read_varint(data, at)
                } else {
                    Ok(0)
                }
            }
        }
    }

    #[inline]
    pub fn next_u32(&mut self) -> Result<u32, ObjectError> {
        u32::from_u64(self.next_u64()?)
    }

    #[inline]
    pub fn next_u8(&mut self) -> Result<u8, ObjectError> {
        u8::from_u64(self.next_u64()?)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "batched dispatch hoists codec matching out of row loops"
    )]
    fn fill_int<T: ColumnInt>(&mut self, out: &mut [T]) -> Result<(), ObjectError> {
        let n = out.len();
        if n == 0 {
            return Ok(());
        }
        match self {
            Self::Constant { value, remaining } => {
                if n > *remaining {
                    return Err(ObjectError::Truncated);
                }
                out.fill(T::from_u64(*value)?);
                *remaining -= n;
                Ok(())
            }
            Self::VarintPlain {
                data,
                at,
                remaining,
            } => {
                if n > *remaining {
                    return Err(ObjectError::Truncated);
                }
                let mut pos = *at;
                for slot in out.iter_mut() {
                    *slot = T::from_u64(read_varint(data, &mut pos)?)?;
                }
                *at = pos;
                *remaining -= n;
                Ok(())
            }
            Self::VarintDelta {
                data,
                at,
                prev,
                remaining,
            } => {
                if n > *remaining {
                    return Err(ObjectError::Truncated);
                }
                let mut pos = *at;
                let mut p = *prev;
                for slot in out.iter_mut() {
                    let raw = read_varint(data, &mut pos)?;
                    p = p.wrapping_add(zigzag_decode(raw).cast_unsigned());
                    *slot = T::from_u64(p)?;
                }
                *at = pos;
                *prev = p;
                *remaining -= n;
                Ok(())
            }
            Self::DictVarint {
                dict,
                data,
                at,
                remaining,
            } => {
                if n > *remaining {
                    return Err(ObjectError::Truncated);
                }
                let mut pos = *at;
                let table = dict.as_slice();
                for slot in out.iter_mut() {
                    let idx = usize::try_from(read_varint(data, &mut pos)?)
                        .map_err(|_| ObjectError::Layout("dictionary index overflow".into()))?;
                    let val = *table.get(idx).ok_or_else(|| {
                        ObjectError::Layout("dictionary index out of bounds".into())
                    })?;
                    *slot = T::from_u64(val)?;
                }
                *at = pos;
                *remaining -= n;
                Ok(())
            }
            Self::Binned2b {
                classes,
                mantissa,
                idx,
                at,
                acc,
                bits,
            } => {
                let Some(cls_slice) = classes.get(*idx..*idx + n) else {
                    return Err(ObjectError::Truncated);
                };
                let mut pos = *at;
                let mut a = *acc;
                let mut b = *bits;
                for (slot, &cls) in out.iter_mut().zip(cls_slice) {
                    let val = decode_binned_2b_step(cls, mantissa, &mut pos, &mut a, &mut b)?;
                    *slot = T::from_u64(val)?;
                }
                *idx += n;
                *at = pos;
                *acc = a;
                *bits = b;
                Ok(())
            }
            Self::NonZeroBitmap {
                bitmap,
                data,
                at,
                idx,
                count,
            } => {
                if *idx + n > *count {
                    return Err(ObjectError::Truncated);
                }
                let mut pos = *at;
                let base = *idx;
                for (j, slot) in out.iter_mut().enumerate() {
                    let i = base + j;
                    let byte = bitmap.get(i >> 3).copied().unwrap_or(0);
                    let val = if (byte >> (i & 7)) & 1 != 0 {
                        read_varint(data, &mut pos)?
                    } else {
                        0
                    };
                    *slot = T::from_u64(val)?;
                }
                *idx = base + n;
                *at = pos;
                Ok(())
            }
        }
    }

    pub fn fill_u64(&mut self, out: &mut [u64]) -> Result<(), ObjectError> {
        self.fill_int(out)
    }

    pub fn fill_u32(&mut self, out: &mut [u32]) -> Result<(), ObjectError> {
        self.fill_int(out)
    }

    pub fn fill_u8(&mut self, out: &mut [u8]) -> Result<(), ObjectError> {
        self.fill_int(out)
    }

    pub fn finish(self) -> Result<(), ObjectError> {
        match self {
            Self::Constant { remaining, .. } => {
                if remaining != 0 {
                    return Err(ObjectError::Layout("unconsumed constant column".into()));
                }
                Ok(())
            }
            Self::VarintPlain {
                data,
                at,
                remaining,
            }
            | Self::VarintDelta {
                data,
                at,
                remaining,
                ..
            } => {
                if remaining != 0 || at != data.len() {
                    return Err(ObjectError::Layout(
                        "trailing bytes in varint column".into(),
                    ));
                }
                Ok(())
            }
            Self::DictVarint {
                data,
                at,
                remaining,
                ..
            } => {
                if remaining != 0 || at != data.len() {
                    return Err(ObjectError::Layout(
                        "trailing bytes in dictionary column".into(),
                    ));
                }
                Ok(())
            }
            Self::Binned2b {
                classes,
                mantissa,
                idx,
                mut at,
                mut acc,
                mut bits,
            } => {
                if idx != classes.len() {
                    return Err(ObjectError::Layout(
                        "unconsumed binned-2b class entries".into(),
                    ));
                }
                let extra_bytes = (bits / 8) as usize;
                if extra_bytes > 0 {
                    let kept_bits = bits - (bits / 8) * 8;
                    if (acc >> kept_bits) != 0 {
                        return Err(ObjectError::Layout(
                            "trailing bytes or non-zero padding in binned-2b mantissa".into(),
                        ));
                    }
                    let rem_mask = if kept_bits == 0 {
                        0
                    } else {
                        (1_u128 << kept_bits) - 1
                    };
                    acc &= rem_mask;
                    bits = kept_bits;
                    at = at.saturating_sub(extra_bytes);
                }
                if at != mantissa.len() || (bits > 0 && acc != 0) {
                    return Err(ObjectError::Layout(
                        "trailing bytes or non-zero padding in binned-2b mantissa".into(),
                    ));
                }
                Ok(())
            }
            Self::NonZeroBitmap {
                data,
                at,
                idx,
                count,
                ..
            } => {
                if idx != count || at != data.len() {
                    return Err(ObjectError::Layout(
                        "trailing bytes in nonzero bitmap column".into(),
                    ));
                }
                Ok(())
            }
        }
    }
}
