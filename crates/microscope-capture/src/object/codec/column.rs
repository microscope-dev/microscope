use super::encodings::{
    decode_binned_2b, decode_dict_u64_budgeted, decode_nonzero_u64, decode_varints,
    delta_decode_u64_in_place, read_varint, zigzag_decode,
};
use super::{Coding, DecodeBudget};
use crate::object::{MAX_TOTAL_ROWS, ObjectError};

#[derive(Debug, Clone, Copy)]
pub struct DecodedColumn<'a> {
    pub coding: Coding,
    pub key_col: u8,
    pub constant_val: u64,
    pub data: &'a [u8],
    pub bypass: &'a [u8],
}

impl<'a> DecodedColumn<'a> {
    pub fn decode_u64(
        &self,
        count: usize,
        budget: Option<&DecodeBudget>,
    ) -> Result<Vec<u64>, ObjectError> {
        if count > MAX_TOTAL_ROWS {
            return Err(ObjectError::Limit("row count exceeds limit"));
        }
        if let Some(b) = budget {
            b.take(count.saturating_mul(size_of::<u64>()))?;
        }
        match self.coding {
            Coding::Constant => Ok(vec![self.constant_val; count]),
            Coding::VarintPlain | Coding::VarintDeltaByKey | Coding::VarintRelative => {
                decode_varints(self.data, count)
            }
            Coding::VarintDelta => {
                let mut ints = decode_varints(self.data, count)?;
                delta_decode_u64_in_place(&mut ints);
                Ok(ints)
            }
            Coding::DictVarint => decode_dict_u64_budgeted(self.data, count, budget),
            Coding::Binned2b => decode_binned_2b(self.data, self.bypass, count),
            Coding::NonZeroBitmap => decode_nonzero_u64(self.data, count),
            _ => Err(ObjectError::Layout(format!(
                "unexpected coding {:?} for u64 column",
                self.coding
            ))),
        }
    }

    pub fn decode_raw_u64(
        &self,
        count: usize,
        budget: Option<&DecodeBudget>,
    ) -> Result<Vec<u64>, ObjectError> {
        if count > MAX_TOTAL_ROWS {
            return Err(ObjectError::Limit("row count exceeds limit"));
        }
        if let Some(b) = budget {
            b.take(count.saturating_mul(size_of::<u64>()))?;
        }
        match self.coding {
            Coding::Constant => Ok(vec![self.constant_val; count]),
            Coding::VarintPlain
            | Coding::VarintDelta
            | Coding::VarintDeltaByKey
            | Coding::VarintRelative => decode_varints(self.data, count),
            Coding::DictVarint => decode_dict_u64_budgeted(self.data, count, budget),
            Coding::Binned2b => decode_binned_2b(self.data, self.bypass, count),
            Coding::NonZeroBitmap => decode_nonzero_u64(self.data, count),
            _ => Err(ObjectError::Layout(format!(
                "unexpected coding {:?} for raw u64 column",
                self.coding
            ))),
        }
    }

    pub fn decode_u32(
        &self,
        count: usize,
        budget: Option<&DecodeBudget>,
    ) -> Result<Vec<u32>, ObjectError> {
        if count > MAX_TOTAL_ROWS {
            return Err(ObjectError::Limit("row count exceeds limit"));
        }
        if let Some(b) = budget {
            b.take(count.saturating_mul(size_of::<u32>()))?;
        }
        match self.coding {
            Coding::Constant => {
                let v = u32::try_from(self.constant_val)
                    .map_err(|_| ObjectError::Layout("column value exceeds u32".into()))?;
                Ok(vec![v; count])
            }
            Coding::VarintPlain | Coding::VarintDeltaByKey | Coding::VarintRelative => {
                if count > self.data.len() {
                    return Err(ObjectError::Truncated);
                }
                let mut out = Vec::with_capacity(count);
                let mut at = 0;
                for _ in 0..count {
                    let v = read_varint(self.data, &mut at)?;
                    out.push(
                        u32::try_from(v)
                            .map_err(|_| ObjectError::Layout("column value exceeds u32".into()))?,
                    );
                }
                if at != self.data.len() {
                    return Err(ObjectError::Layout(
                        "trailing bytes in varint column".into(),
                    ));
                }
                Ok(out)
            }
            Coding::VarintDelta => {
                if count > self.data.len() {
                    return Err(ObjectError::Truncated);
                }
                let mut out = Vec::with_capacity(count);
                let mut at = 0;
                let mut prev = 0_u64;
                for _ in 0..count {
                    let raw = read_varint(self.data, &mut at)?;
                    let v = prev.wrapping_add(zigzag_decode(raw).cast_unsigned());
                    prev = v;
                    out.push(
                        u32::try_from(v)
                            .map_err(|_| ObjectError::Layout("column value exceeds u32".into()))?,
                    );
                }
                if at != self.data.len() {
                    return Err(ObjectError::Layout(
                        "trailing bytes in varint column".into(),
                    ));
                }
                Ok(out)
            }
            _ => {
                let vals = self.decode_u64(count, None)?;
                vals.into_iter()
                    .map(|v| {
                        u32::try_from(v)
                            .map_err(|_| ObjectError::Layout("column value exceeds u32".into()))
                    })
                    .collect()
            }
        }
    }

    pub fn decode_u8(
        &self,
        count: usize,
        budget: Option<&DecodeBudget>,
    ) -> Result<Vec<u8>, ObjectError> {
        if count > MAX_TOTAL_ROWS {
            return Err(ObjectError::Limit("row count exceeds limit"));
        }
        if let Some(b) = budget {
            b.take(count)?;
        }
        match self.coding {
            Coding::Constant => {
                let v = u8::try_from(self.constant_val)
                    .map_err(|_| ObjectError::Layout("column value exceeds u8".into()))?;
                Ok(vec![v; count])
            }
            Coding::VarintPlain | Coding::VarintDeltaByKey | Coding::VarintRelative => {
                if count > self.data.len() {
                    return Err(ObjectError::Truncated);
                }
                let mut out = Vec::with_capacity(count);
                let mut at = 0;
                for _ in 0..count {
                    let v = read_varint(self.data, &mut at)?;
                    out.push(
                        u8::try_from(v)
                            .map_err(|_| ObjectError::Layout("column value exceeds u8".into()))?,
                    );
                }
                if at != self.data.len() {
                    return Err(ObjectError::Layout(
                        "trailing bytes in varint column".into(),
                    ));
                }
                Ok(out)
            }
            Coding::VarintDelta => {
                if count > self.data.len() {
                    return Err(ObjectError::Truncated);
                }
                let mut out = Vec::with_capacity(count);
                let mut at = 0;
                let mut prev = 0_u64;
                for _ in 0..count {
                    let raw = read_varint(self.data, &mut at)?;
                    let v = prev.wrapping_add(zigzag_decode(raw).cast_unsigned());
                    prev = v;
                    out.push(
                        u8::try_from(v)
                            .map_err(|_| ObjectError::Layout("column value exceeds u8".into()))?,
                    );
                }
                if at != self.data.len() {
                    return Err(ObjectError::Layout(
                        "trailing bytes in varint column".into(),
                    ));
                }
                Ok(out)
            }
            _ => {
                let vals = self.decode_u64(count, None)?;
                vals.into_iter()
                    .map(|v| {
                        u8::try_from(v)
                            .map_err(|_| ObjectError::Layout("column value exceeds u8".into()))
                    })
                    .collect()
            }
        }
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
    #[expect(
        clippy::cast_possible_truncation,
        clippy::too_many_lines,
        reason = "binned-2b masked low bits fit in u64 and inline dispatch avoids per-element virtual calls"
    )]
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
                                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5],
                                chunk[6], chunk[7],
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
        let v = self.next_u64()?;
        u32::try_from(v).map_err(|_| ObjectError::Layout("column value exceeds u32".into()))
    }

    #[inline]
    pub fn next_u8(&mut self) -> Result<u8, ObjectError> {
        let v = self.next_u64()?;
        u8::try_from(v).map_err(|_| ObjectError::Layout("column value exceeds u8".into()))
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::too_many_lines,
        reason = "binned-2b masked low bits fit in u64 and batched dispatch hoists codec matching out of row loops"
    )]
    pub fn fill_u64(&mut self, out: &mut [u64]) -> Result<(), ObjectError> {
        let n = out.len();
        if n == 0 {
            return Ok(());
        }
        match self {
            Self::Constant { value, remaining } => {
                if n > *remaining {
                    return Err(ObjectError::Truncated);
                }
                out.fill(*value);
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
                    *slot = read_varint(data, &mut pos)?;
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
                    *slot = p;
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
                    *slot = *table.get(idx).ok_or_else(|| {
                        ObjectError::Layout("dictionary index out of bounds".into())
                    })?;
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
                    if cls < 4 {
                        *slot = u64::from(cls);
                        continue;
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
                        if b < rem {
                            if let Some(chunk) = mantissa.get(pos..pos + 8)
                                && b <= 64
                            {
                                let word = u64::from_le_bytes([
                                    chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5],
                                    chunk[6], chunk[7],
                                ]);
                                a |= u128::from(word) << b;
                                b += 64;
                                pos += 8;
                            } else {
                                while b < rem {
                                    let byte = *mantissa.get(pos).ok_or(ObjectError::Truncated)?;
                                    pos += 1;
                                    a |= u128::from(byte) << b;
                                    b += 8;
                                }
                            }
                        }
                        let mask = (1_u64 << rem) - 1;
                        let val = (a as u64) & mask;
                        a >>= rem;
                        b -= rem;
                        val
                    };
                    *slot = ((4_u64 | top2) << rem) | low;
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
                    *slot = if (byte >> (i & 7)) & 1 != 0 {
                        read_varint(data, &mut pos)?
                    } else {
                        0
                    };
                }
                *idx = base + n;
                *at = pos;
                Ok(())
            }
        }
    }

    pub fn fill_u32(&mut self, out: &mut [u32]) -> Result<(), ObjectError> {
        let n = out.len();
        if n == 0 {
            return Ok(());
        }
        match self {
            Self::Constant { value, remaining } => {
                if n > *remaining {
                    return Err(ObjectError::Truncated);
                }
                let v = u32::try_from(*value)
                    .map_err(|_| ObjectError::Layout("column value exceeds u32".into()))?;
                out.fill(v);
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
                    let v = read_varint(data, &mut pos)?;
                    *slot = u32::try_from(v)
                        .map_err(|_| ObjectError::Layout("column value exceeds u32".into()))?;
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
                    *slot = u32::try_from(p)
                        .map_err(|_| ObjectError::Layout("column value exceeds u32".into()))?;
                }
                *at = pos;
                *prev = p;
                *remaining -= n;
                Ok(())
            }
            _ => {
                for slot in out.iter_mut() {
                    *slot = self.next_u32()?;
                }
                Ok(())
            }
        }
    }

    pub fn fill_u8(&mut self, out: &mut [u8]) -> Result<(), ObjectError> {
        let n = out.len();
        if n == 0 {
            return Ok(());
        }
        if let Self::Constant { value, remaining } = self {
            if n > *remaining {
                return Err(ObjectError::Truncated);
            }
            let v = u8::try_from(*value)
                .map_err(|_| ObjectError::Layout("column value exceeds u8".into()))?;
            out.fill(v);
            *remaining -= n;
            return Ok(());
        }
        for slot in out.iter_mut() {
            *slot = self.next_u8()?;
        }
        Ok(())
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
