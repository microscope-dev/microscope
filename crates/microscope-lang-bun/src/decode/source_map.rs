//! Decoder for Bun's in-memory `InternalSourceMap` blob format
//! (`src/sourcemap/InternalSourceMap.rs`) and `bun_wyhash::hash` (Wyhash final4).

const HEADER_SIZE: usize = 32;
const SYNC_ENTRY_SIZE: usize = 24;
const WINDOW_HEADER_SIZE: usize = 32;
const STREAM_TAIL_PAD: usize = 1;
const SYNC_INTERVAL: u8 = 64;
const FLAG_HAS_GEN_LINE_EXCEPTIONS: u8 = 1 << 2;
const FLAG_HAS_SRC_IDX: u8 = 1 << 3;

const MAX_SYNC_ENTRIES: usize = 1 << 20;

/// Remapped original source coordinates (0-based line and column, plus source index).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OriginalLocation {
    pub line: i32,
    pub column: i32,
    pub source_index: i32,
}

#[derive(Debug, Clone, Copy)]
struct SyncEntry {
    gen_line: i32,
    gen_col: i32,
    byte_offset: u32,
    orig_line: i32,
    orig_col: i32,
    src_idx: i32,
}

impl SyncEntry {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let i32_at = |off: usize| -> Option<i32> {
            Some(i32::from_le_bytes(
                bytes.get(off..off + 4)?.try_into().ok()?,
            ))
        };
        let u32_at = |off: usize| -> Option<u32> {
            Some(u32::from_le_bytes(
                bytes.get(off..off + 4)?.try_into().ok()?,
            ))
        };
        Some(Self {
            gen_line: i32_at(0)?,
            gen_col: i32_at(4)?,
            byte_offset: u32_at(8)?,
            orig_line: i32_at(12)?,
            orig_col: i32_at(16)?,
            src_idx: i32_at(20)?,
        })
    }

    const fn less_or_equal(self, line: i32, col: i32) -> bool {
        self.gen_line < line || (self.gen_line == line && self.gen_col <= col)
    }
}

#[derive(Debug, Clone, Copy)]
struct State {
    gen_line: i32,
    gen_col: i32,
    orig_line: i32,
    orig_col: i32,
    src_idx: i32,
}

impl State {
    const fn less_or_equal(self, line: i32, col: i32) -> bool {
        self.gen_line < line || (self.gen_line == line && self.gen_col <= col)
    }
}

const fn zigzag_decode(value: u32) -> i32 {
    (value >> 1).cast_signed() ^ -((value & 1).cast_signed())
}

fn read_varint(bytes: &[u8], pos: &mut usize) -> Option<i32> {
    let mut i = *pos;
    let first = *bytes.get(i)?;
    i += 1;
    if first < 0x80 {
        *pos = i;
        return Some(zigzag_decode(u32::from(first)));
    }
    let mut result = u32::from(first & 0x7f);
    let mut shift = 7_u32;
    loop {
        if shift > 28 {
            break;
        }
        let byte = *bytes.get(i)?;
        i += 1;
        result |= u32::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    *pos = i;
    Some(zigzag_decode(result))
}

fn read_u16(bytes: &[u8], pos: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(pos..pos + 2)?.try_into().ok()?,
    ))
}

fn read_u32(bytes: &[u8], pos: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(pos..pos + 4)?.try_into().ok()?,
    ))
}

fn read_u64(bytes: &[u8], pos: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        bytes.get(pos..pos + 8)?.try_into().ok()?,
    ))
}

const fn test_bit(mask: u64, idx: u8) -> bool {
    (mask >> idx) & 1 != 0
}

/// Validates the 32-byte header of a Bun `InternalSourceMap` blob and returns
/// its declared `total_len` when plausible.
#[must_use]
pub fn validate_header(header: &[u8]) -> Option<usize> {
    if header.len() < HEADER_SIZE {
        return None;
    }
    let total_len = usize::try_from(read_u64(header, 0)?).ok()?;
    let sync_count = usize::try_from(read_u32(header, 24)?).ok()?;
    let stream_offset = usize::try_from(read_u32(header, 28)?).ok()?;
    if sync_count == 0 || sync_count > MAX_SYNC_ENTRIES {
        return None;
    }
    let sync_end = HEADER_SIZE.checked_add(sync_count.checked_mul(SYNC_ENTRY_SIZE)?)?;
    if stream_offset < sync_end || total_len < stream_offset.checked_add(STREAM_TAIL_PAD)? {
        return None;
    }
    Some(total_len)
}

/// Looks up 0-based `(gen_line, gen_col)` in a Bun `InternalSourceMap` blob and
/// returns the matching 0-based original location on that generated line.
#[allow(
    clippy::too_many_lines,
    reason = "InternalSourceMap binary sync-table search and bitmask delta window decoder is a single pass"
)]
#[must_use]
pub fn find(blob: &[u8], gen_line: i32, gen_col: i32) -> Option<OriginalLocation> {
    let total_len = validate_header(blob)?;
    if total_len != blob.len() {
        return None;
    }
    let sync_count = usize::try_from(read_u32(blob, 24)?).ok()?;
    let stream_offset = usize::try_from(read_u32(blob, 28)?).ok()?;
    let sync_end = HEADER_SIZE.checked_add(sync_count.checked_mul(SYNC_ENTRY_SIZE)?)?;
    let sync_bytes = blob.get(HEADER_SIZE..sync_end)?;
    let stream = blob.get(stream_offset..)?;

    // Binary search sync entries for the last entry <= (gen_line, gen_col).
    let mut lo = 0_usize;
    let mut hi = sync_count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let entry = SyncEntry::parse(sync_bytes.get(mid * SYNC_ENTRY_SIZE..)?)?;
        if entry.less_or_equal(gen_line, gen_col) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    let idx = lo.checked_sub(1)?;
    let entry = SyncEntry::parse(sync_bytes.get(idx * SYNC_ENTRY_SIZE..)?)?;

    let start = usize::try_from(entry.byte_offset).ok()?;
    let wh = stream.get(start..start.checked_add(WINDOW_HEADER_SIZE)?)?;
    let count = (*wh.first()?).min(SYNC_INTERVAL);
    let flags = *wh.get(1)?;
    let gen_col_len = usize::from(read_u16(wh, 2)?);
    let orig_line_len = usize::from(read_u16(wh, 4)?);
    let orig_col_len = usize::from(read_u16(wh, 6)?);
    let gen_line_mask = read_u64(wh, 8)?;
    let orig_line_eq_mask = read_u64(wh, 16)?;
    let orig_col_eq_mask = read_u64(wh, 24)?;

    let mut gen_col_pos = start.checked_add(WINDOW_HEADER_SIZE)?;
    let mut orig_line_exc_pos = gen_col_pos.checked_add(gen_col_len)?;
    let mut orig_col_exc_pos = orig_line_exc_pos.checked_add(orig_line_len)?;
    let mut rare_pos = orig_col_exc_pos.checked_add(orig_col_len)?;

    let mut gen_line_exc_pos = 0_usize;
    let mut gen_line_exc_next_idx = 0xff_u8;
    if (flags & FLAG_HAS_GEN_LINE_EXCEPTIONS) != 0 {
        gen_line_exc_pos = rare_pos;
        gen_line_exc_next_idx = *stream.get(rare_pos)?;
        let mut pairs = 0_u8;
        while *stream.get(rare_pos)? != 0xff {
            if pairs >= SYNC_INTERVAL - 1 {
                return None;
            }
            pairs += 1;
            rare_pos += 1;
            read_varint(stream, &mut rare_pos)?;
        }
        rare_pos += 1;
    }

    let (src_idx_eq_mask, mut src_idx_exc_pos) = if (flags & FLAG_HAS_SRC_IDX) != 0 {
        (read_u64(stream, rare_pos)?, rare_pos.checked_add(8)?)
    } else {
        (u64::MAX, 0_usize)
    };

    let mut state = State {
        gen_line: entry.gen_line,
        gen_col: entry.gen_col,
        orig_line: entry.orig_line,
        orig_col: entry.orig_col,
        src_idx: entry.src_idx,
    };
    let mut best = state;

    for delta_idx in 0..count.saturating_sub(1) {
        let mut d_gen_line = i32::from(test_bit(gen_line_mask, delta_idx));
        let Some(d_gen_col) = read_varint(stream, &mut gen_col_pos) else {
            break;
        };
        let mut d_orig_line = if test_bit(orig_line_eq_mask, delta_idx) {
            d_gen_line
        } else {
            let Some(v) = read_varint(stream, &mut orig_line_exc_pos) else {
                break;
            };
            v
        };
        let d_orig_col = if test_bit(orig_col_eq_mask, delta_idx) {
            d_gen_col
        } else {
            let Some(v) = read_varint(stream, &mut orig_col_exc_pos) else {
                break;
            };
            v
        };

        let mut nxt = state;
        if flags != 0 {
            if gen_line_exc_next_idx == delta_idx {
                let mut p = gen_line_exc_pos.saturating_add(1);
                let Some(v) = read_varint(stream, &mut p) else {
                    break;
                };
                d_gen_line = v;
                if test_bit(orig_line_eq_mask, delta_idx) {
                    d_orig_line = d_gen_line;
                }
                gen_line_exc_pos = p;
                let Some(&next_idx) = stream.get(p) else {
                    break;
                };
                gen_line_exc_next_idx = next_idx;
            }
            if (flags & FLAG_HAS_SRC_IDX) != 0 && !test_bit(src_idx_eq_mask, delta_idx) {
                let Some(d_src) = read_varint(stream, &mut src_idx_exc_pos) else {
                    break;
                };
                nxt.src_idx = nxt.src_idx.wrapping_add(d_src);
            }
        }

        if d_gen_line != 0 {
            nxt.gen_line = nxt.gen_line.wrapping_add(d_gen_line);
            nxt.gen_col = d_gen_col;
        } else {
            nxt.gen_col = nxt.gen_col.wrapping_add(d_gen_col);
        }
        nxt.orig_line = nxt.orig_line.wrapping_add(d_orig_line);
        nxt.orig_col = nxt.orig_col.wrapping_add(d_orig_col);

        if !nxt.less_or_equal(gen_line, gen_col) {
            break;
        }
        best = nxt;
        state = nxt;
    }

    (best.gen_line == gen_line).then_some(OriginalLocation {
        line: best.orig_line,
        column: best.orig_col,
        source_index: best.src_idx,
    })
}

/// Computes `bun_wyhash::hash(bytes)` (Wyhash final4 with seed 0) used by Bun's
/// `SavedSourceMap` table to hash file paths.
#[must_use]
pub fn bun_wyhash(input: &[u8]) -> u64 {
    const SECRET: [u64; 4] = [
        0xa076_1d64_78bd_642f,
        0xe703_7ed1_a0b4_28db,
        0x8ebc_6af0_9c88_c6e3,
        0x5899_65cc_7537_4cc3,
    ];

    let mum = |a: u64, b: u64| -> (u64, u64) {
        let x = u128::from(a).wrapping_mul(u128::from(b));
        #[expect(clippy::cast_possible_truncation, reason = "low/high 64 bits of u128")]
        (x as u64, (x >> 64) as u64)
    };
    let mix = |a: u64, b: u64| -> u64 {
        let (lo, hi) = mum(a, b);
        lo ^ hi
    };
    let r4 = |slice: &[u8], off: usize| -> u64 {
        let mut arr = [0_u8; 4];
        if let Some(src) = slice.get(off..off + 4) {
            arr.copy_from_slice(src);
        }
        u64::from(u32::from_le_bytes(arr))
    };
    let r8 = |slice: &[u8], off: usize| -> u64 {
        let mut arr = [0_u8; 8];
        if let Some(src) = slice.get(off..off + 8) {
            arr.copy_from_slice(src);
        }
        u64::from_le_bytes(arr)
    };

    let s0 = mix(SECRET[0], SECRET[1]);
    let mut state = [s0, s0, s0];
    let (a, b);

    if input.len() <= 16 {
        if input.len() >= 4 {
            let quarter = (input.len() >> 3) << 2;
            let head_len = quarter + 4;
            let tail_off = input.len() - head_len;
            a = (r4(input, 0) << 32) | r4(input, quarter);
            b = (r4(input, tail_off + quarter) << 32) | r4(input, tail_off);
        } else if let Some(&first) = input.first() {
            let mid = input.get(input.len() >> 1).copied().unwrap_or(first);
            let last = input.last().copied().unwrap_or(first);
            a = (u64::from(first) << 16) | (u64::from(mid) << 8) | u64::from(last);
            b = 0;
        } else {
            a = 0;
            b = 0;
        }
    } else {
        let mut rest = input;
        if input.len() >= 48 {
            while rest.len() > 48 {
                state[0] = mix(r8(rest, 0) ^ SECRET[1], r8(rest, 8) ^ state[0]);
                state[1] = mix(r8(rest, 16) ^ SECRET[2], r8(rest, 24) ^ state[1]);
                state[2] = mix(r8(rest, 32) ^ SECRET[3], r8(rest, 40) ^ state[2]);
                rest = rest.get(48..).unwrap_or_default();
            }
            state[0] ^= state[1] ^ state[2];
        }
        while rest.len() > 16 {
            state[0] = mix(r8(rest, 0) ^ SECRET[1], r8(rest, 8) ^ state[0]);
            rest = rest.get(16..).unwrap_or_default();
        }
        a = r8(input, input.len() - 16);
        b = r8(input, input.len() - 8);
    }

    let (lo, hi) = mum(a ^ SECRET[1], b ^ state[0]);
    mix(lo ^ SECRET[0] ^ (input.len() as u64), hi ^ SECRET[1])
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn zigzag_encode(v: i32) -> u32 {
        ((v << 1) ^ (v >> 31)).cast_unsigned()
    }

    fn write_varint(out: &mut Vec<u8>, v: i32) {
        let mut u = zigzag_encode(v);
        while u >= 0x80 {
            out.push(u8::try_from(u & 0x7f).expect("7-bit chunk") | 0x80);
            u >>= 7;
        }
        out.push(u8::try_from(u).expect("final varint byte fits u8"));
    }

    #[test]
    fn decodes_single_window_internal_source_map() {
        // Seed: (gen 0:0 -> orig 0:0), delta 0: (gen 1:4 -> orig 2:4), delta 1: (gen 1:10 -> orig 2:10)
        let mut gen_col = Vec::new();
        write_varint(&mut gen_col, 4); // delta 0: new line, col = 4
        write_varint(&mut gen_col, 6); // delta 1: same line, col += 6 -> 10

        let mut orig_line = Vec::new();
        write_varint(&mut orig_line, 2); // delta 0: d_orig_line = 2 (!= d_gen_line = 1)

        let gen_line_mask = 1_u64 << 0; // delta 0 advances gen_line by 1
        let orig_line_eq_mask = 1_u64 << 1; // delta 1 has d_orig_line == d_gen_line (0)
        let orig_col_eq_mask = 0b11_u64; // both deltas have d_orig_col == d_gen_col

        let mut stream = Vec::new();
        stream.push(3); // count = 3
        stream.push(0); // flags = 0
        stream.extend_from_slice(&u16::try_from(gen_col.len()).expect("len").to_le_bytes());
        stream.extend_from_slice(&u16::try_from(orig_line.len()).expect("len").to_le_bytes());
        stream.extend_from_slice(&0_u16.to_le_bytes());
        stream.extend_from_slice(&gen_line_mask.to_le_bytes());
        stream.extend_from_slice(&orig_line_eq_mask.to_le_bytes());
        stream.extend_from_slice(&orig_col_eq_mask.to_le_bytes());
        stream.extend_from_slice(&gen_col);
        stream.extend_from_slice(&orig_line);
        stream.push(0); // STREAM_TAIL_PAD

        let stream_offset = HEADER_SIZE + SYNC_ENTRY_SIZE;
        let total_len = stream_offset + stream.len();
        let mut blob = Vec::with_capacity(total_len);
        blob.extend_from_slice(&(total_len as u64).to_le_bytes());
        blob.extend_from_slice(&3_u64.to_le_bytes());
        blob.extend_from_slice(&0_u32.to_le_bytes());
        blob.extend_from_slice(&0_u32.to_le_bytes());
        blob.extend_from_slice(&1_u32.to_le_bytes());
        blob.extend_from_slice(&u32::try_from(stream_offset).expect("off").to_le_bytes());
        // SyncEntry: gen 0:0, byte_offset 0, orig 0:0, src_idx 0
        blob.extend_from_slice(&[0_u8; SYNC_ENTRY_SIZE]);
        blob.extend_from_slice(&stream);

        assert_eq!(
            find(&blob, 0, 0),
            Some(OriginalLocation {
                line: 0,
                column: 0,
                source_index: 0,
            })
        );
        assert_eq!(
            find(&blob, 1, 5),
            Some(OriginalLocation {
                line: 2,
                column: 4,
                source_index: 0,
            })
        );
        assert_eq!(
            find(&blob, 1, 12),
            Some(OriginalLocation {
                line: 2,
                column: 10,
                source_index: 0,
            })
        );
        assert_eq!(find(&blob, 2, 0), None);
    }

    proptest! {
        #[test]
        fn internal_source_map_find_never_panics(
            blob in proptest::collection::vec(any::<u8>(), 0..512),
            line in any::<i32>(),
            col in any::<i32>(),
        ) {
            let _ = find(&blob, line, col);
        }
    }
}
