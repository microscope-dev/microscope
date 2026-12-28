//! Decoder for `JavaScriptCore` `ExpressionInfo` and `CachedExpressionInfo`
//! compressed bytecode-to-source tables (`Source/JavaScriptCore/bytecode/ExpressionInfo.cpp`).

const HEADER_SHIFT: u32 = 27;
const MULTI_BIT_SHIFT: u32 = 26;
const FIRST_FIELD_ID_SHIFT: u32 = 23;
const DUO_FIRST_VALUE_SHIFT: u32 = 13;
const DUO_SECOND_FIELD_ID_SHIFT: u32 = 10;
const MULTI_SIZE_SHIFT: u32 = 18;
const MULTI_FIRST_FIELD_SHIFT: u32 = 15;
const FIELD_ID_BITS: u32 = 3;
const FIELD_ID_MASK: u32 = 0x7;
const INVALID_FIELD_ID: u32 = 0x7;
const MULTI_SIZE_MASK: u32 = 0x1f;
const SPECIAL_HEADER: u32 = 31;
const WIDE_HEADER: u32 = 30;
const SPECIAL_VALUE_MASK: u32 = (1 << 26) - 1;
const SINGLE_VALUE_BITS: u32 = 23;
const DUO_VALUE_BITS: u32 = 10;
const DIVOT_SHIFT: u32 = 16;
const DIVOT_BITS: u32 = 11;
const DIVOT_BIAS: i32 = 1 << (DIVOT_BITS - 1);
const START_SHIFT: u32 = 8;
const BYTE_MASK: u32 = 0xff;
const DIVOT_MASK: u32 = (1 << DIVOT_BITS) - 1;

const MAX_WORDS_PER_DECODE: usize = 1 << 20;

/// One decoded `ExpressionInfo` entry mapping a bytecode offset to a source divot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Entry {
    pub inst_pc: u32,
    pub divot: u32,
    pub start_offset: u32,
    pub end_offset: u32,
}

/// Header extracted from a `CachedExpressionInfo` record in a persistent bytecode payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CachedHeader {
    pub chapters: u32,
    pub encoded_count: u32,
    pub extensions_count: u32,
    pub payload_offset: usize,
}

/// Parses a `CachedExpressionInfo` record header (`u32 encoded_count`, varint
/// `chapters`, varint `extensions`, aligned to 4 bytes).
#[must_use]
pub fn parse_cached_header(bytes: &[u8]) -> Option<CachedHeader> {
    let encoded_count = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?);
    let mut pos = 4_usize;
    let chapters = read_uleb32(bytes, &mut pos)?;
    let extensions_count = read_uleb32(bytes, &mut pos)?;
    let payload_offset = pos.checked_add(3)? & !3;
    Some(CachedHeader {
        chapters,
        encoded_count,
        extensions_count,
        payload_offset,
    })
}

fn read_uleb32(bytes: &[u8], pos: &mut usize) -> Option<u32> {
    let mut result = 0_u32;
    let mut shift = 0_u32;
    for _ in 0..5 {
        let byte = *bytes.get(*pos)?;
        *pos += 1;
        result |= u32::from(byte & 0x7f).checked_shl(shift)?;
        if byte & 0x80 == 0 {
            return Some(result);
        }
        shift += 7;
    }
    None
}

const fn sign_extend(value: u32, bits: u32) -> i32 {
    if bits >= 32 {
        return value.cast_signed();
    }
    let shift = 32 - bits;
    ((value << shift).cast_signed()) >> shift
}

const fn zero_extend(value: u32, bits: u32) -> u32 {
    if bits >= 32 {
        return value;
    }
    value & ((1_u32 << bits) - 1)
}

#[derive(Default)]
struct Diff {
    inst_pc: u32,
    divot: i32,
    start: u32,
    end: u32,
}

impl Diff {
    const fn add_field(&mut self, field_id: u32, raw: u32, bits: u32) {
        match field_id {
            0 => self.inst_pc = self.inst_pc.wrapping_add(zero_extend(raw, bits)),
            1 => self.divot = self.divot.wrapping_add(sign_extend(raw, bits)),
            2 => self.start = self.start.wrapping_add(zero_extend(raw, bits)),
            3 => self.end = self.end.wrapping_add(zero_extend(raw, bits)),
            _ => {}
        }
    }
}

fn read_u32_word(bytes: &[u8], word_index: usize) -> Option<u32> {
    let off = word_index.checked_mul(4)?;
    let slice = bytes.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

/// Finds the `ExpressionInfo` entry for `target_inst_pc` inside a payload.
///
/// The payload contains `chapters` (`2 * u32` each) followed by `encoded_count`
/// normal `EncodedInfo` words and `extensions_count` extension words. Mirrors
/// `ExpressionInfo::entryForInstPC` + `ExpressionInfo::Decoder::decode`:
/// returns the last entry whose `inst_pc <= target_inst_pc`.
#[allow(
    clippy::too_many_lines,
    reason = "ExpressionInfo chapter seek and Basic/Wide/Extended instruction decoder is a single state machine"
)]
#[must_use]
pub fn find_entry(
    payload: &[u8],
    chapters: u32,
    encoded_count: u32,
    extensions_count: u32,
    target_inst_pc: u32,
) -> Option<Entry> {
    let chapters_usize = usize::try_from(chapters).ok()?;
    let encoded_usize = usize::try_from(encoded_count).ok()?;
    let ext_usize = usize::try_from(extensions_count).ok()?;
    if encoded_usize == 0
        || encoded_usize > MAX_WORDS_PER_DECODE
        || ext_usize > MAX_WORDS_PER_DECODE
    {
        return None;
    }

    let encoded_start_word = chapters_usize.checked_mul(2)?;
    let total_words = encoded_start_word
        .checked_add(encoded_usize)?
        .checked_add(ext_usize)?;
    if total_words.checked_mul(4)? > payload.len() {
        return None;
    }

    // Binary search chapter marks (`struct Chapter { u32 startInstPC; u32 startEncodedInfoIndex; }`)
    // to jump near `target_inst_pc`.
    let mut start_index = 0_usize;
    if chapters_usize > 0 {
        let mut lo = 0_usize;
        let mut hi = chapters_usize;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let ch_pc = read_u32_word(payload, mid * 2)?;
            if ch_pc <= target_inst_pc {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo > 0 {
            let idx = usize::try_from(read_u32_word(payload, (lo - 1) * 2 + 1)?).ok()?;
            if idx < encoded_usize {
                start_index = idx;
            }
        }
    }

    let words = payload.get(encoded_start_word * 4..total_words * 4)?;
    let all_words_len = encoded_usize + ext_usize;

    let mut entry = Entry::default();
    let mut found = false;
    let mut next_idx = start_index;
    let mut steps = 0_usize;

    while next_idx < encoded_usize {
        steps += 1;
        if steps > encoded_usize.saturating_add(16) {
            return None;
        }

        let mut cur = next_idx;
        let mut diff = Diff::default();
        let mut saved_idx: Option<usize> = None;
        let mut has_abs_pc = false;
        let mut cur_pc = entry.inst_pc;
        let mut value = read_u32_word(words, cur)?;

        let mut wide_steps = 0_usize;
        while value >= (WIDE_HEADER << HEADER_SHIFT) {
            wide_steps += 1;
            if wide_steps > 32 {
                return None;
            }

            let is_special = value >= (SPECIAL_HEADER << HEADER_SHIFT);
            let is_multi = ((value >> MULTI_BIT_SHIFT) & 1) != 0;
            let first_field = (value >> FIRST_FIELD_ID_SHIFT) & FIELD_ID_MASK;

            if is_special {
                if is_multi {
                    if saved_idx.is_some() {
                        return None;
                    }
                    let ext_offset = usize::try_from(value & SPECIAL_VALUE_MASK).ok()?;
                    saved_idx = Some(cur);
                    let target = cur.checked_add(ext_offset)?;
                    if target < encoded_usize || target >= all_words_len {
                        return None;
                    }
                    cur = target;
                    value = read_u32_word(words, cur)?;
                    continue;
                }
                has_abs_pc = true;
                cur_pc = 0;
                diff = Diff::default();
                diff.add_field(0, value & SPECIAL_VALUE_MASK, 26);
            } else if first_field == INVALID_FIELD_ID && !is_multi {
                // ExtensionEnd: return to original stream right after the Extension word.
                let resume = saved_idx.take()?;
                cur = resume;
            } else if first_field == INVALID_FIELD_ID {
                let num_fields = usize::try_from((value >> MULTI_SIZE_SHIFT) & MULTI_SIZE_MASK)
                    .ok()?
                    .min(4);
                let mut shift = MULTI_FIRST_FIELD_SHIFT;
                for _ in 0..num_fields {
                    cur = cur.checked_add(1)?;
                    let field_id = (value >> shift) & FIELD_ID_MASK;
                    let word = read_u32_word(words, cur)?;
                    diff.add_field(field_id, word, 32);
                    shift = shift.saturating_sub(FIELD_ID_BITS);
                }
            } else if is_multi {
                let field2 = (value >> DUO_SECOND_FIELD_ID_SHIFT) & FIELD_ID_MASK;
                diff.add_field(first_field, value >> DUO_FIRST_VALUE_SHIFT, DUO_VALUE_BITS);
                diff.add_field(field2, value, DUO_VALUE_BITS);
            } else {
                diff.add_field(first_field, value, SINGLE_VALUE_BITS);
            }

            cur = cur.checked_add(1)?;
            value = read_u32_word(words, cur)?;
        }

        // Decode terminating Basic word.
        let basic_pc = value >> HEADER_SHIFT;
        let biased_divot = ((value >> DIVOT_SHIFT) & DIVOT_MASK).cast_signed() - DIVOT_BIAS;
        let basic_start = (value >> START_SHIFT) & BYTE_MASK;
        let basic_end = value & BYTE_MASK;

        let new_pc = cur_pc.wrapping_add(diff.inst_pc).wrapping_add(basic_pc);
        if new_pc > target_inst_pc {
            break;
        }

        let base_divot = if has_abs_pc { 0 } else { entry.divot };
        entry.inst_pc = new_pc;
        entry.divot = base_divot
            .wrapping_add_signed(diff.divot)
            .wrapping_add_signed(biased_divot);
        entry.start_offset = diff.start.wrapping_add(basic_start);
        entry.end_offset = diff.end.wrapping_add(basic_end);
        found = true;

        next_idx = saved_idx.unwrap_or(cur).checked_add(1)?;
    }

    found.then_some(entry)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn encode_basic(inst_pc: u32, divot_delta: i32, start: u32, end: u32) -> u32 {
        let biased = u32::try_from(divot_delta + DIVOT_BIAS).expect("biased divot");
        (inst_pc << HEADER_SHIFT) | (biased << DIVOT_SHIFT) | (start << START_SHIFT) | end
    }

    #[test]
    fn decodes_basic_and_wide_entries() {
        let mut payload = Vec::new();
        // Entry 0: pc=4, divot=100, start=2, end=5
        payload.extend_from_slice(&encode_basic(4, 100, 2, 5).to_le_bytes());
        // Entry 1: SingleWide divot +2000, Basic pc +8, divot +5
        let single_divot = (WIDE_HEADER << HEADER_SHIFT) | (1 << FIRST_FIELD_ID_SHIFT) | 0x7d0;
        payload.extend_from_slice(&single_divot.to_le_bytes());
        payload.extend_from_slice(&encode_basic(8, 5, 1, 3).to_le_bytes());

        assert_eq!(find_entry(&payload, 0, 3, 0, 3), None);
        assert_eq!(
            find_entry(&payload, 0, 3, 0, 4),
            Some(Entry {
                inst_pc: 4,
                divot: 100,
                start_offset: 2,
                end_offset: 5,
            })
        );
        assert_eq!(
            find_entry(&payload, 0, 3, 0, 11),
            Some(Entry {
                inst_pc: 4,
                divot: 100,
                start_offset: 2,
                end_offset: 5,
            })
        );
        assert_eq!(
            find_entry(&payload, 0, 3, 0, 12),
            Some(Entry {
                inst_pc: 12,
                divot: 2105,
                start_offset: 1,
                end_offset: 3,
            })
        );
    }

    #[test]
    fn parses_cached_expression_info_header() {
        // encoded_count = 7, chapters = 0, extensions = 2 -> offset 6 -> aligned to 8
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&7_u32.to_le_bytes());
        bytes.push(0);
        bytes.push(2);
        bytes.extend_from_slice(&[0, 0]);
        assert_eq!(
            parse_cached_header(&bytes),
            Some(CachedHeader {
                chapters: 0,
                encoded_count: 7,
                extensions_count: 2,
                payload_offset: 8,
            })
        );
    }

    proptest! {
        #[test]
        fn find_entry_never_panics_on_arbitrary_bytes(
            payload in proptest::collection::vec(any::<u8>(), 0..512),
            chapters in 0_u32..8,
            encoded in 0_u32..128,
            extensions in 0_u32..32,
            target in any::<u32>(),
        ) {
            let _ = find_entry(&payload, chapters, encoded, extensions, target);
            let _ = parse_cached_header(&payload);
        }
    }
}
