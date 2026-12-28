//! Decoder for `JavaScriptCore` 64-bit packed `CodeOrigin` words
//! (`Source/JavaScriptCore/bytecode/CodeOrigin.h`).

const MASK_OUT_OF_LINE: u64 = 1;
const MASK_INVALID: u64 = 2;
const MASK_OUT_OF_LINE_PTR: u64 = !7_u64;

/// Decoded contents of a `CodeOrigin` word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodedOrigin {
    /// Inline packed `(bytecode_offset, inline_call_frame)`.
    ///
    /// `BytecodeIndex::asBits()` stores `(offset << 2) | checkpoint`, so
    /// `bytecode_offset` is already shifted right by 2.
    Inline {
        bytecode_offset: u32,
        inline_call_frame: u64,
    },
    /// Out-of-line `OutOfLineCodeOrigin*` pointer in the target process.
    /// The target struct is `{ InlineCallFrame* inlineCallFrame; uint32_t bytecodeIndexBits; }`.
    OutOfLine(u64),
}

/// Decodes a 64-bit `CodeOrigin::m_compositeValue` word for a target with
/// `effective_address_width` virtual address bits (typically 48 on x86-64/Linux
/// and 36 or 48 on arm64/macOS).
#[must_use]
pub fn decode_composite(composite: u64, effective_address_width: u64) -> Option<DecodedOrigin> {
    if !(32..64).contains(&effective_address_width) {
        return None;
    }
    if (composite & MASK_INVALID) != 0 {
        return None;
    }
    if (composite & MASK_OUT_OF_LINE) != 0 {
        let ptr = composite & MASK_OUT_OF_LINE_PTR;
        return (ptr != 0).then_some(DecodedOrigin::OutOfLine(ptr));
    }

    let pointer_mask = ((1_u64 << effective_address_width) - 1) & MASK_OUT_OF_LINE_PTR;
    let inline_call_frame = composite & pointer_mask;
    let bytecode_bits = u32::try_from(composite >> effective_address_width).ok()?;
    // `BytecodeIndex::offset()` shifts off the low 2 checkpoint bits.
    let bytecode_offset = bytecode_bits >> 2;
    Some(DecodedOrigin::Inline {
        bytecode_offset,
        inline_call_frame,
    })
}

/// Decodes the `(inline_call_frame, bytecode_offset)` pair from 12 bytes of an
/// `OutOfLineCodeOrigin` struct.
#[must_use]
pub fn decode_out_of_line(bytes: &[u8]) -> Option<(u64, u32)> {
    let inline_call_frame = u64::from_le_bytes(bytes.get(..8)?.try_into().ok()?);
    let bytecode_bits = u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?);
    if bytecode_bits == u32::MAX {
        return None;
    }
    Some((inline_call_frame, bytecode_bits >> 2))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn decodes_inline_invalid_and_out_of_line_origins() {
        // Inline: offset 0x24 (bits = 0x90) at bit 48, InlineCallFrame* = 0x7f12_3456_7890.
        let ptr = 0x7f12_3456_7890_u64;
        let composite = ((0x24_u64 << 2) << 48) | ptr;
        assert_eq!(
            decode_composite(composite, 48),
            Some(DecodedOrigin::Inline {
                bytecode_offset: 0x24,
                inline_call_frame: ptr,
            })
        );
        // Invalid bit set.
        assert_eq!(decode_composite(MASK_INVALID, 48), None);
        // Out-of-line bit set.
        assert_eq!(
            decode_composite(ptr | MASK_OUT_OF_LINE, 48),
            Some(DecodedOrigin::OutOfLine(ptr))
        );
        // Out-of-line struct decode.
        let mut ool = Vec::new();
        ool.extend_from_slice(&ptr.to_le_bytes());
        ool.extend_from_slice(&(0x100_u32 << 2).to_le_bytes());
        assert_eq!(decode_out_of_line(&ool), Some((ptr, 0x100)));
    }

    proptest! {
        #[test]
        fn decode_composite_never_panics(word in any::<u64>(), width in 0_u64..128) {
            let _ = decode_composite(word, width);
        }
    }
}
