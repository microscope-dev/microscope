//! Reads deferred function names from JSC bytecode cache records
//! (`CachedFunctionExecutable`) when `UnlinkedFunctionExecutable::m_nameIsDeferred`
//! is set (common under `bun build --compile --bytecode`).

use crate::layout::{BunLayout, Constant, Field};
use crate::reader::Memory;

const HAS_CALL_SLOT: u32 = 1 << 0;
const HAS_CONSTRUCT_SLOT: u32 = 1 << 1;
const HAS_NAME: u32 = 1 << 2;
const UPDATABLE: u32 = 1 << 5;

const MAX_DEFERRED_NAME_LEN: usize = 256;

/// Reads a deferred function name from an `UnlinkedFunctionExecutable` whose
/// `m_nameIsDeferred` flag is set.
pub(super) fn read_deferred_name<M: Memory + ?Sized>(
    mem: &mut M,
    layout: &BunLayout,
    unlinked_fn: u64,
) -> Option<String> {
    let members_deferred = mem.read_u8(
        unlinked_fn
            .checked_add(layout.field(Field::UnlinkedFunctionExecutableMembersAreDeferred))?,
    )?;
    if members_deferred == 0 {
        return None;
    }

    let decoder = mem.read_u64(
        unlinked_fn.checked_add(layout.field(Field::UnlinkedFunctionExecutablePendingDecoder))?,
    )?;
    let record = mem.read_u64(
        unlinked_fn.checked_add(layout.field(Field::UnlinkedFunctionExecutablePendingRecord))?,
    )?;
    if decoder == 0 || record == 0 {
        return None;
    }

    let header = mem.read_u32(record)?;
    if (header & HAS_NAME) == 0 {
        return None;
    }

    let mut offset = 4_u64;
    if (header & UPDATABLE) != 0 {
        offset =
            offset.checked_add(layout.constant(Constant::CachedFunctionExecutableMetadataSize))?;
    }
    if (header & HAS_CALL_SLOT) != 0 {
        offset = offset.checked_add(4)?;
    }
    if (header & HAS_CONSTRUCT_SLOT) != 0 {
        offset = offset.checked_add(4)?;
    }

    let slot_addr = record.checked_add(offset)?;
    let slot = mem.read_u32(slot_addr)?;
    match slot & 3 {
        // Inline 1-3 Latin-1 bytes packed directly inside the 32-bit slot.
        1 => {
            let raw = slot.to_le_bytes();
            let len = usize::from((raw[0] >> 2) & 3);
            if len == 0 || len > 3 {
                return None;
            }
            let slice = raw.get(1..1 + len)?;
            Some(decode_latin1(slice))
        }
        // External string table ordinal (`decoder->m_externalStrings`).
        2 => {
            let ordinal = u64::from(slot >> 2);
            read_external_string(mem, layout, decoder, ordinal)
        }
        // Relative signed offset from `slot_addr` to `CachedUniquedStringImpl`.
        0 => {
            let rel = i64::from(slot.cast_signed());
            let target = slot_addr.checked_add_signed(rel)?;
            read_cached_uniqued_string(mem, target)
        }
        // Empty slot (3) or invalid tag.
        _ => None,
    }
}

fn read_external_string<M: Memory + ?Sized>(
    mem: &mut M,
    layout: &BunLayout,
    decoder: u64,
    ordinal: u64,
) -> Option<String> {
    let table_ptr =
        mem.read_u64(decoder.checked_add(layout.field(Field::DecoderExternalStrings))?)?;
    if table_ptr == 0 {
        return None;
    }
    let bytes_off = layout.field(Field::DecoderStringTableBytes);
    let buf_ptr = mem.read_u64(table_ptr.checked_add(bytes_off)?)?;
    let buf_len = mem.read_u64(table_ptr.checked_add(bytes_off.checked_add(8)?)?)?;
    let count = u64::from(
        mem.read_u32(table_ptr.checked_add(layout.field(Field::DecoderStringTableCount))?)?,
    );
    if buf_ptr == 0 || ordinal >= count {
        return None;
    }

    let offset_pos = 4_u64.checked_add(ordinal.checked_mul(4)?)?;
    if offset_pos.checked_add(4)? > buf_len {
        return None;
    }
    let entry_off = u64::from(mem.read_u32(buf_ptr.checked_add(offset_pos)?)?);
    if entry_off.checked_add(8)? > buf_len {
        return None;
    }

    let entry_addr = buf_ptr.checked_add(entry_off)?;
    let w0 = mem.read_u32(entry_addr)?;
    let is_8bit = (w0 >> 31) != 0;
    let len = usize::try_from(w0 & 0x7fff_ffff)
        .ok()?
        .min(MAX_DEFERRED_NAME_LEN);
    if len == 0 {
        return None;
    }
    let data_addr = entry_addr.checked_add(8)?;
    let byte_len = if is_8bit { len } else { len.checked_mul(2)? };
    if entry_off.checked_add(8)?.checked_add(byte_len as u64)? > buf_len {
        return None;
    }
    read_chars(mem, data_addr, len, is_8bit)
}

fn read_cached_uniqued_string<M: Memory + ?Sized>(mem: &mut M, target: u64) -> Option<String> {
    let w0 = mem.read_u32(target)?;
    let len = usize::try_from(w0 & ((1_u32 << 27) - 1))
        .ok()?
        .min(MAX_DEFERRED_NAME_LEN);
    let is_8bit = ((w0 >> 27) & 1) != 0;
    if len == 0 {
        return None;
    }
    // `CachedUniquedStringImpl` has 3 u32 header fields (`m_length_bits`, `m_hash`, `m_ordinal`).
    let data_addr = target.checked_add(12)?;
    read_chars(mem, data_addr, len, is_8bit)
}

fn read_chars<M: Memory + ?Sized>(
    mem: &mut M,
    addr: u64,
    len: usize,
    is_8bit: bool,
) -> Option<String> {
    if is_8bit {
        let mut buf = vec![0_u8; len];
        mem.read_exact(addr, &mut buf)?;
        Some(decode_latin1(&buf))
    } else {
        let mut buf = vec![0_u8; len.checked_mul(2)?];
        mem.read_exact(addr, &mut buf)?;
        let (chunks, _) = buf.as_chunks::<2>();
        let units: Vec<u16> = chunks.iter().map(|c| u16::from_le_bytes(*c)).collect();
        Some(String::from_utf16_lossy(&units))
    }
}

fn decode_latin1(bytes: &[u8]) -> String {
    if bytes.is_ascii() {
        String::from_utf8_lossy(bytes).into_owned()
    } else {
        bytes.iter().map(|&b| char::from(b)).collect()
    }
}
