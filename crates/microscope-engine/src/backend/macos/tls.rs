//! Mach-O thread-local variable (TLV) resolution on macOS arm64.
//!
//! Each Mach-O thread-local variable has a 24-byte descriptor in
//! `__DATA,__thread_vars`:
//! - On macOS 15/26/27 (`dyld` compact TLV thunk, `ldr w16, [x0, #8]`):
//!   `{ thunk: u64, key: u32, offset: u32, metadata: u64 }`.
//! - On macOS 14 (`ldr x16, [x0, #8]`):
//!   `{ thunk: u64, key: u64, offset: u64 }`.
//!
//! Inspecting the first instruction of `thunk` selects the exact layout
//! without OS-version heuristics. For a thread whose `TPIDRRO_EL0 & !7`
//! (`THREAD_IDENTIFIER_INFO.thread_handle`) points to Darwin's pthread TSD
//! slot array, the variable's address is `*(u64*)(tsd_base + key * 8) + offset`.

#![allow(dead_code)]

use std::sync::Arc;

use crate::VirtualAddress;

use super::task::MacosTask;

/// Resolves a Mach-O TLV descriptor at `descriptor_address` for the thread
/// whose Darwin pthread TSD array starts at `tsd_base` (`TPIDRRO_EL0 & !7`).
pub fn resolve_macho_tlv(
    task: &MacosTask,
    tsd_base: u64,
    descriptor_address: u64,
) -> std::result::Result<VirtualAddress, Arc<str>> {
    if tsd_base == 0 {
        return Err("thread has no Darwin TSD base (TPIDRRO_EL0 is zero)".into());
    }
    let mut desc = [0_u8; 24];
    task.read_memory_exact(descriptor_address, &mut desc)
        .map_err(|e| {
            Arc::<str>::from(format!(
                "failed to read Mach-O TLV descriptor at {descriptor_address:#x}: {e}"
            ))
        })?;

    let thunk = read_u64(&desc, 0);
    let compact_32 = is_compact_32bit_tlv_thunk(task, thunk);
    let (key, offset) = if compact_32 {
        (
            u64::from(read_u32(&desc, 8)),
            u64::from(read_u32(&desc, 12)),
        )
    } else {
        (read_u64(&desc, 8), read_u64(&desc, 16))
    };

    let slot_addr = key
        .checked_mul(8)
        .and_then(|byte_off| tsd_base.checked_add(byte_off))
        .ok_or_else(|| Arc::<str>::from("Mach-O TLV TSD slot address overflow"))?;

    let block_base = task.read_u64(slot_addr).map_err(|e| {
        Arc::<str>::from(format!(
            "failed to read Darwin TSD slot {key} at {slot_addr:#x}: {e}"
        ))
    })?;
    if block_base == 0 {
        return Err("thread-local variable has not been initialized on this thread yet".into());
    }
    let addr = block_base
        .checked_add(offset)
        .ok_or_else(|| Arc::<str>::from("Mach-O TLV address overflow"))?;
    Ok(VirtualAddress::new(addr))
}

/// Checks whether `thunk` starts with a 32-bit `ldr w*, [x0, #8]` (`0xb9400800`
/// mask `0xffc003e0`) as emitted by macOS 15+/26/27 `dyld`'s `_tlv_get_addr`.
fn is_compact_32bit_tlv_thunk(task: &MacosTask, raw_thunk: u64) -> bool {
    let thunk = raw_thunk & 0x0000_7fff_ffff_ffff;
    if thunk == 0 {
        return false;
    }
    task.read_u32(thunk)
        .is_ok_and(|insn| (insn & 0xffff_ffe0) == 0xb940_0800)
}

fn read_u32(bytes: &[u8], off: usize) -> u32 {
    bytes
        .get(off..off + 4)
        .and_then(|s| <[u8; 4]>::try_from(s).ok())
        .map_or(0, u32::from_le_bytes)
}

fn read_u64(bytes: &[u8], off: usize) -> u64 {
    bytes
        .get(off..off + 8)
        .and_then(|s| <[u8; 8]>::try_from(s).ok())
        .map_or(0, u64::from_le_bytes)
}
