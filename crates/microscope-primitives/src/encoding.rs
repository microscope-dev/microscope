//! Low-level encoding, byte-reading, varint, hex, float16, and histogram helpers
//! shared across native and `wasm32` Microscope crates.

/// Decodes a single ASCII hex digit into `0..=15`.
#[must_use]
pub const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Converts an IEEE 754 binary16 bit pattern to `f64`.
#[must_use]
pub fn f16_to_f64(bits: u16) -> f64 {
    let sign = u64::from((bits >> 15) & 1);
    let exp = u64::from((bits >> 10) & 0x1f);
    let frac = u64::from(bits & 0x3ff);
    if exp == 0 {
        if frac == 0 {
            return f64::from_bits(sign << 63);
        }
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

/// Encodes an unsigned 64-bit integer as LEB128 into `out`.
pub fn write_uleb128(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
            out.push(byte);
        } else {
            out.push(byte);
            break;
        }
    }
}

/// Decodes an unsigned 64-bit LEB128 integer from `bytes` starting at `*at`.
///
/// Returns `None` on truncation or overflow past 64 bits (10th byte > `0x01`).
pub fn read_uleb128(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let first = *bytes.get(*at)?;
    if first < 0x80 {
        *at += 1;
        return Some(u64::from(first));
    }
    read_uleb128_slow(bytes, at)
}

#[cold]
fn read_uleb128_slow(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut result = 0_u64;
    let mut shift = 0_u32;
    for _ in 0..10 {
        let byte = *bytes.get(*at)?;
        *at += 1;
        if shift == 63 && (byte & 0xfe) != 0 {
            return None;
        }
        result |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(result);
        }
        shift += 7;
    }
    None
}

/// Decodes an unsigned 64-bit LEB128 integer from a slice cursor, advancing `*cur`.
pub fn read_uleb128_slice(cur: &mut &[u8]) -> Option<u64> {
    let mut at = 0;
    let value = read_uleb128(cur, &mut at)?;
    *cur = cur.get(at..)?;
    Some(value)
}

/// Reads a single byte from `bytes` at `offset`.
#[must_use]
pub fn read_u8(bytes: &[u8], offset: usize) -> Option<u8> {
    bytes.get(offset).copied()
}

/// Reads a little-endian `u16` from `bytes` at `offset`.
#[must_use]
pub fn read_u16_le(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([*slice.first()?, *slice.get(1)?]))
}

/// Reads a little-endian `u32` from `bytes` at `offset`.
#[must_use]
pub fn read_u32_le(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    let arr: [u8; 4] = slice.try_into().ok()?;
    Some(u32::from_le_bytes(arr))
}

/// Reads a little-endian `u64` from `bytes` at `offset`.
#[must_use]
pub fn read_u64_le(bytes: &[u8], offset: usize) -> Option<u64> {
    let slice = bytes.get(offset..offset.checked_add(8)?)?;
    let arr: [u8; 8] = slice.try_into().ok()?;
    Some(u64::from_le_bytes(arr))
}

/// Reads a little-endian `i32` from `bytes` at `offset`.
#[must_use]
pub fn read_i32_le(bytes: &[u8], offset: usize) -> Option<i32> {
    read_u32_le(bytes, offset).map(u32::cast_signed)
}

/// Reads a little-endian `i64` from `bytes` at `offset`.
#[must_use]
pub fn read_i64_le(bytes: &[u8], offset: usize) -> Option<i64> {
    read_u64_le(bytes, offset).map(u64::cast_signed)
}

/// Downscales contiguous exponential histogram bucket counts by `shift` levels
/// (`shift >= 0`), merging adjacent indices `(2k, 2k+1)` into bucket `k` per round.
#[must_use]
pub fn downscale_exp_bucket_counts(offset: i32, counts: &[u64], shift: i32) -> (i32, Vec<u64>) {
    if counts.is_empty() || shift <= 0 {
        return (offset, counts.to_vec());
    }
    let mut cur_offset = offset;
    let mut cur = counts.to_vec();
    for _ in 0..shift.min(20) {
        if cur.is_empty() {
            break;
        }
        let first_idx = cur_offset;
        let last_idx = cur_offset.saturating_add(i32::try_from(cur.len()).unwrap_or(i32::MAX) - 1);
        let new_first = first_idx >> 1;
        let new_last = last_idx >> 1;
        let new_len = usize::try_from(new_last.saturating_sub(new_first).saturating_add(1))
            .unwrap_or(0)
            .min(4096);
        let mut next = vec![0_u64; new_len];
        for (i, &c) in cur.iter().enumerate() {
            let idx = cur_offset.saturating_add(i32::try_from(i).unwrap_or(0));
            let target = (idx >> 1).saturating_sub(new_first);
            if let Ok(ti) = usize::try_from(target)
                && let Some(slot) = next.get_mut(ti)
            {
                *slot = slot.saturating_add(c);
            }
        }
        cur_offset = new_first;
        cur = next;
    }
    (cur_offset, cur)
}

/// Defines a compact, compile-time-verified string-named enum with `ALL`, `COUNT`,
/// `name()`, `named()`, and `index()`.
#[macro_export]
macro_rules! define_string_entries {
    ($(#[$meta:meta])* $repr:ty, $kind:ident { $($(#[$doc:meta])* $variant:ident = $name:literal,)* }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[repr($repr)]
        pub enum $kind {
            $($(#[$doc])* $variant,)*
        }

        impl $kind {
            pub const ALL: &[Self] = &[$(Self::$variant,)*];
            pub const COUNT: usize = Self::ALL.len();

            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }

            #[must_use]
            pub fn named(name: &str) -> Option<Self> {
                Self::ALL.iter().copied().find(|entry| entry.name() == name)
            }

            #[must_use]
            pub const fn index(self) -> usize {
                self as usize
            }
        }

        #[expect(
            clippy::indexing_slicing,
            reason = "evaluated at compile time, where an index out of bounds fails the build"
        )]
        const _: () = {
            assert!(
                $kind::COUNT <= <$repr>::MAX as usize + 1,
                "a layout's entries outnumber their repr discriminants",
            );
            let mut at = 0;
            while at < $kind::COUNT {
                assert!(
                    $kind::ALL[at].index() == at,
                    "a layout entry's index is not its place in ALL",
                );
                let name = $kind::ALL[at].name().as_bytes();
                let mut before = 0;
                while before < at {
                    let other = $kind::ALL[before].name().as_bytes();
                    let mut same = name.len() == other.len();
                    let mut byte = 0;
                    while same && byte < name.len() {
                        same = name[byte] == other[byte];
                        byte += 1;
                    }
                    assert!(!same, "duplicate entry name in define_string_entries!");
                    before += 1;
                }
                at += 1;
            }
        };
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_and_f16_basics() {
        assert_eq!(hex_nibble(b'0'), Some(0));
        assert_eq!(hex_nibble(b'a'), Some(10));
        assert_eq!(hex_nibble(b'F'), Some(15));
        assert_eq!(hex_nibble(b'g'), None);

        assert_eq!(f16_to_f64(0x0000).to_bits(), 0.0_f64.to_bits());
        assert_eq!(f16_to_f64(0x8000).to_bits(), (-0.0_f64).to_bits());
        assert!((f16_to_f64(0x3c00) - 1.0).abs() < f64::EPSILON);
        assert!(f16_to_f64(0x7c00).is_infinite() && f16_to_f64(0x7c00).is_sign_positive());
        assert!(f16_to_f64(0xfc00).is_infinite() && f16_to_f64(0xfc00).is_sign_negative());
        assert!(f16_to_f64(0x7e00).is_nan());
    }

    #[test]
    fn uleb128_roundtrip_and_bounds() {
        for v in [0, 1, 127, 128, 16383, 16384, u64::from(u32::MAX), u64::MAX] {
            let mut buf = Vec::new();
            write_uleb128(v, &mut buf);
            let mut at = 0;
            assert_eq!(read_uleb128(&buf, &mut at), Some(v));
            assert_eq!(at, buf.len());
            let mut slice = buf.as_slice();
            assert_eq!(read_uleb128_slice(&mut slice), Some(v));
            assert!(slice.is_empty());
        }
        // Overflow 10th byte (> 0x01)
        let bad = [0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x02];
        let mut at = 0;
        assert_eq!(read_uleb128(&bad, &mut at), None);
    }
}
