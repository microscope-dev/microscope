//! Decoder for `JavaScriptCore` `PCToCodeOriginMap` (`Source/JavaScriptCore/jit/PCToCodeOriginMap.cpp`).

const MAX_MAP_ENTRIES: usize = 1 << 20;

/// Decoded `CodeOrigin` entry returned by [`find_pc`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MappedOrigin {
    /// Raw `BytecodeIndex::offset()` (already unshifted; byte offset in bytecode stream).
    pub bytecode_offset: u32,
    /// Raw `InlineCallFrame*` pointer in the target process, or `0` if not inlined.
    pub inline_call_frame: u64,
}

fn read_u8(buf: &[u8], pos: &mut usize) -> Option<u8> {
    let b = *buf.get(*pos)?;
    *pos += 1;
    Some(b)
}

fn read_i8(buf: &[u8], pos: &mut usize) -> Option<i8> {
    Some(read_u8(buf, pos)?.cast_signed())
}

fn read_u64(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let end = pos.checked_add(8)?;
    let slice = buf.get(*pos..end)?;
    *pos = end;
    Some(u64::from_le_bytes(slice.try_into().ok()?))
}

fn read_i64(buf: &[u8], pos: &mut usize) -> Option<i64> {
    Some(read_u64(buf, pos)?.cast_signed())
}

/// Decodes the delta-compressed `PCToCodeOriginMap` streams to find the
/// `CodeOrigin` covering `pc`.
///
/// Both `compressed_pcs` and `compressed_origins` come from target process
/// memory; truncated or corrupted buffers return `None` without panicking.
#[must_use]
pub fn find_pc(
    pc_range_start: u64,
    pc_range_end: u64,
    compressed_pcs: &[u8],
    compressed_origins: &[u8],
    pc: u64,
) -> Option<MappedOrigin> {
    if pc < pc_range_start || pc > pc_range_end {
        return None;
    }

    let mut pc_pos = 0_usize;
    let mut origin_pos = 0_usize;
    let mut current_pc = 0_u64;
    let mut current_bytecode = 0_i64;
    let mut current_inline = 0_u64;

    for _ in 0..MAX_MAP_ENTRIES {
        if pc_pos >= compressed_pcs.len() || origin_pos >= compressed_origins.len() {
            return None;
        }

        let previous_pc = current_pc;
        let pc_byte = read_u8(compressed_pcs, &mut pc_pos)?;
        let pc_delta = if pc_byte == 0 {
            read_u64(compressed_pcs, &mut pc_pos)?
        } else {
            u64::from(pc_byte)
        };
        current_pc = current_pc.checked_add(pc_delta)?;

        let previous_origin = MappedOrigin {
            bytecode_offset: u32::try_from(current_bytecode).unwrap_or(0),
            inline_call_frame: current_inline,
        };

        let bc_byte = read_i8(compressed_origins, &mut origin_pos)?;
        let bc_delta = if bc_byte == 0 {
            read_i64(compressed_origins, &mut origin_pos)?
        } else {
            i64::from(bc_byte)
        };
        current_bytecode = current_bytecode.wrapping_add(bc_delta);

        let has_inline = read_i8(compressed_origins, &mut origin_pos)?;
        current_inline = match has_inline {
            0 => 0,
            1 => read_u64(compressed_origins, &mut origin_pos)?,
            _ => return None,
        };

        if previous_pc != 0 {
            let end_of_range = current_pc.checked_sub(1)?;
            if previous_pc <= pc && pc <= end_of_range {
                return Some(previous_origin);
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn finds_pc_in_delta_compressed_ranges() {
        // Range 1: [0x1000, 0x1020) -> bc 12, inline 0
        // Range 2: [0x1020, 0x1200) -> bc 400, inline 0x7000
        // Sentinel end at 0x1200.
        let mut pcs = Vec::new();
        pcs.push(0);
        pcs.extend_from_slice(&0x1000_u64.to_le_bytes());
        pcs.push(0x20);
        pcs.push(0);
        pcs.extend_from_slice(&0x1e0_u64.to_le_bytes());

        let mut origins = Vec::new();
        // entry 0: bc delta = +12, inline = 0
        origins.push(12_i8.cast_unsigned());
        origins.push(0);
        // entry 1: bc delta = +388 (sentinel), inline = 0x7000
        origins.push(0);
        origins.extend_from_slice(&388_i64.to_le_bytes());
        origins.push(1);
        origins.extend_from_slice(&0x7000_u64.to_le_bytes());
        // entry 2: sentinel end
        origins.push(0);
        origins.extend_from_slice(&0_i64.to_le_bytes());
        origins.push(1);
        origins.extend_from_slice(&0x7000_u64.to_le_bytes());

        assert_eq!(find_pc(0x1000, 0x11ff, &pcs, &origins, 0x0fff), None);
        assert_eq!(
            find_pc(0x1000, 0x11ff, &pcs, &origins, 0x1000),
            Some(MappedOrigin {
                bytecode_offset: 12,
                inline_call_frame: 0,
            })
        );
        assert_eq!(
            find_pc(0x1000, 0x11ff, &pcs, &origins, 0x101f),
            Some(MappedOrigin {
                bytecode_offset: 12,
                inline_call_frame: 0,
            })
        );
        assert_eq!(
            find_pc(0x1000, 0x11ff, &pcs, &origins, 0x1020),
            Some(MappedOrigin {
                bytecode_offset: 400,
                inline_call_frame: 0x7000,
            })
        );
        assert_eq!(
            find_pc(0x1000, 0x11ff, &pcs, &origins, 0x11ff),
            Some(MappedOrigin {
                bytecode_offset: 400,
                inline_call_frame: 0x7000,
            })
        );
        assert_eq!(find_pc(0x1000, 0x11ff, &pcs, &origins, 0x1200), None);
    }

    proptest! {
        #[test]
        fn find_pc_never_panics_on_arbitrary_bytes(
            start in any::<u64>(),
            end in any::<u64>(),
            pcs in proptest::collection::vec(any::<u8>(), 0..256),
            origins in proptest::collection::vec(any::<u8>(), 0..256),
            pc in any::<u64>(),
        ) {
            let _ = find_pc(start, end, &pcs, &origins, pc);
        }
    }
}
