//! Discovers Bun's in-memory `SavedSourceMap` table inside `VirtualMachine`
//! and remaps transpiled JavaScript positions back to original JS/TS/JSX
//! lines and columns.

use foldhash::HashMap;

use crate::decode::source_map::{self, OriginalLocation};
use crate::reader::Memory;

/// Maximum bytes of `VirtualMachine` scanned when locating `SavedSourceMap`.
const VM_SCAN_BYTES: usize = 64 * 1024;
/// Maximum hash table capacity accepted when validating a candidate table.
const MAX_HASH_CAPACITY: usize = 1 << 20;
/// Maximum `InternalSourceMap` blob size copied from the target process (4 MiB).
const MAX_SOURCE_MAP_BYTES: usize = 4 * 1024 * 1024;
/// Candidate slot strides for `Option<(u64, Value)>` in Bun's `zig_hash_map::HashMap`.
const SLOT_STRIDES: [usize; 4] = [32, 24, 40, 16];
/// Mask stripping upper 16 pointer-tag bits (Bun tagged pointers / TBI).
const UNTAG_PTR_MASK: u64 = 0x0000_ffff_ffff_ffff;

/// Cached per-process state for discovering and querying Bun's `SavedSourceMap`.
#[derive(Debug, Default)]
pub(super) struct SourceMapCache {
    /// Discovered `(offset_in_vm, slot_stride)` for the process's `SavedSourceMap`.
    discovered: Option<(usize, usize)>,
    /// Number of failed discovery attempts (bounded so processes without maps don't rescan).
    discovery_attempts: u32,
    /// Cached raw `InternalSourceMap` blobs keyed by source URL hash.
    /// `None` caches a negative lookup for a hash already checked.
    blobs: HashMap<u64, Option<Vec<u8>>>,
}

impl SourceMapCache {
    /// Looks up the original 0-based `(line, col)` for `url` at transpiled
    /// 0-based `(gen_line, gen_col)`.
    pub(crate) fn remap<M: Memory + ?Sized>(
        &mut self,
        mem: &mut M,
        bun_vm: u64,
        url: &str,
        gen_line: i32,
        gen_col: i32,
    ) -> Option<OriginalLocation> {
        if bun_vm == 0 || url.is_empty() {
            return None;
        }
        let hash = source_map::bun_wyhash(url.as_bytes());
        if let Some(cached) = self.blobs.get(&hash) {
            let blob = cached.as_ref()?;
            return source_map::find(blob, gen_line, gen_col);
        }

        if self.discovered.is_none() {
            if self.discovery_attempts >= 8 {
                return None;
            }
            self.discovery_attempts += 1;
            self.discovered = discover_map(mem, bun_vm, hash);
        }

        let (offset, stride) = self.discovered?;
        let blob = lookup_blob_at_offset(mem, bun_vm, offset, stride, hash);
        let result = blob
            .as_deref()
            .and_then(|bytes| source_map::find(bytes, gen_line, gen_col));
        self.blobs.insert(hash, blob);
        result
    }
}

/// Parsed header of a `bun_collections::zig_hash_map::HashMap`:
/// `metadata: Vec<u8>` (24 B), `slots: Vec<Option<(u64, Value)>>` (24 B),
/// `size: u32` (4 B), `available: u32` (4 B) = 56 bytes.
#[derive(Debug, Clone, Copy)]
struct MapHeader {
    capacity: usize,
    meta_ptr: u64,
    slots_ptr: u64,
    size: u32,
}

fn parse_map_header(bytes: &[u8], off: usize) -> Option<MapHeader> {
    // Rust `Vec<T>` stores 3 words (`cap`, `ptr`, `len` — or `ptr`, `cap`, `len`),
    // where `cap == len == capacity` (power of two) and the remaining word is the heap pointer.
    let (m_cap, meta_ptr) = parse_vec_triple(bytes, off)?;
    let (s_cap, slots_ptr) = parse_vec_triple(bytes, off.checked_add(24)?)?;
    if m_cap != s_cap {
        return None;
    }
    let size = read_u32_le(bytes, off.checked_add(48)?)?;
    let available = read_u32_le(bytes, off.checked_add(52)?)?;
    if size == 0 || (size as usize) > m_cap || (available as usize) > m_cap {
        return None;
    }
    Some(MapHeader {
        capacity: m_cap,
        meta_ptr,
        slots_ptr,
        size,
    })
}

fn parse_vec_triple(bytes: &[u8], off: usize) -> Option<(usize, u64)> {
    let w0 = read_u64_le(bytes, off)?;
    let w1 = read_u64_le(bytes, off.checked_add(8)?)?;
    let w2 = read_u64_le(bytes, off.checked_add(16)?)?;
    // Match `(cap, ptr, len)` (current rustc) or `(ptr, cap, len)`.
    let (cap_u64, ptr) = if w0 == w2 && is_plausible_heap_ptr(w1) {
        (w0, w1)
    } else if w1 == w2 && is_plausible_heap_ptr(w0) {
        (w1, w0)
    } else {
        return None;
    };
    let cap = usize::try_from(cap_u64).ok()?;
    if cap == 0 || !cap.is_power_of_two() || cap > MAX_HASH_CAPACITY {
        return None;
    }
    Some((cap, ptr))
}

/// Scans `VirtualMachine` for Bun's `SavedSourceMap` `HashMap` containing
/// `target_hash` and yielding a valid `InternalSourceMap` blob.
fn discover_map<M: Memory + ?Sized>(
    mem: &mut M,
    bun_vm: u64,
    target_hash: u64,
) -> Option<(usize, usize)> {
    let mut vm_bytes = vec![0_u8; VM_SCAN_BYTES];
    let mut read_len = 0_usize;
    while read_len < VM_SCAN_BYTES {
        let end = (read_len + 4096).min(VM_SCAN_BYTES);
        let Some(slice) = vm_bytes.get_mut(read_len..end) else {
            break;
        };
        if mem
            .read_exact(bun_vm.checked_add(read_len as u64)?, slice)
            .is_none()
        {
            break;
        }
        read_len = end;
    }
    if read_len < 56 {
        return None;
    }

    let mut off = 0_usize;
    while off + 56 <= read_len {
        if let Some(hdr) = parse_map_header(&vm_bytes, off) {
            for stride in SLOT_STRIDES {
                if lookup_blob_in_map(mem, hdr, stride, target_hash).is_some() {
                    return Some((off, stride));
                }
            }
        }
        off += 8;
    }
    None
}

fn lookup_blob_at_offset<M: Memory + ?Sized>(
    mem: &mut M,
    bun_vm: u64,
    offset: usize,
    stride: usize,
    target_hash: u64,
) -> Option<Vec<u8>> {
    let mut raw = [0_u8; 56];
    mem.read_exact(bun_vm.checked_add(offset as u64)?, &mut raw)?;
    let hdr = parse_map_header(&raw, 0)?;
    lookup_blob_in_map(mem, hdr, stride, target_hash)
}

fn lookup_blob_in_map<M: Memory + ?Sized>(
    mem: &mut M,
    hdr: MapHeader,
    stride: usize,
    target_hash: u64,
) -> Option<Vec<u8>> {
    if hdr.size == 0 || hdr.capacity == 0 || !hdr.capacity.is_power_of_two() {
        return None;
    }
    let mask = hdr.capacity - 1;
    let fingerprint = ((target_hash >> 57) as u8) | 0x80;
    let start = usize::try_from(target_hash & (mask as u64)).ok()?;
    let max_probes = hdr.capacity.min(256);

    let mut idx = start;
    let mut slot_buf = [0_u8; 40];
    let slot_slice = slot_buf.get_mut(..stride)?;

    for _ in 0..max_probes {
        let meta = mem.read_u8(hdr.meta_ptr.checked_add(idx as u64)?)?;
        if meta == 0 {
            return None;
        }
        if meta == fingerprint {
            let slot_addr = hdr
                .slots_ptr
                .checked_add((idx as u64).checked_mul(stride as u64)?)?;
            mem.read_exact(slot_addr, slot_slice)?;
            if slot_contains_key(slot_slice, target_hash) {
                return extract_blob_from_slot(mem, slot_slice, target_hash);
            }
        }
        idx = (idx + 1) & mask;
    }
    None
}

fn slot_contains_key(slot: &[u8], target_hash: u64) -> bool {
    read_u64_le(slot, 0) == Some(target_hash) || read_u64_le(slot, 8) == Some(target_hash)
}

/// Extracts an `InternalSourceMap` blob from a matched `Option<(u64, Value)>`
/// slot. Supports both `Value::Internal(Box<[u8]>)` (direct pointer to the
/// `InternalSourceMap` header) and `Value::Parsed(Arc<ParsedSourceMap>)`
/// (one level of indirection to a struct holding the blob pointer).
fn extract_blob_from_slot<M: Memory + ?Sized>(
    mem: &mut M,
    slot: &[u8],
    target_hash: u64,
) -> Option<Vec<u8>> {
    let mut off = 0_usize;
    while off + 8 <= slot.len() {
        let word = read_u64_le(slot, off)?;
        off += 8;
        if word == target_hash {
            continue;
        }
        let ptr = word & UNTAG_PTR_MASK;
        if !is_plausible_heap_ptr(ptr) {
            continue;
        }
        if let Some(blob) = try_read_blob_at(mem, ptr) {
            return Some(blob);
        }
        // Check one indirection for `Value::Parsed(Arc<ParsedSourceMap>)`.
        let mut inner = [0_u8; 96];
        if mem.read_exact(ptr, &mut inner).is_some() {
            let mut ioff = 0_usize;
            while ioff + 8 <= inner.len() {
                let cand = read_u64_le(&inner, ioff)? & UNTAG_PTR_MASK;
                ioff += 8;
                if is_plausible_heap_ptr(cand)
                    && cand != ptr
                    && let Some(blob) = try_read_blob_at(mem, cand)
                {
                    return Some(blob);
                }
            }
        }
    }
    None
}

fn try_read_blob_at<M: Memory + ?Sized>(mem: &mut M, addr: u64) -> Option<Vec<u8>> {
    let mut header = [0_u8; 32];
    mem.read_exact(addr, &mut header)?;
    let total_len = source_map::validate_header(&header)?;
    if total_len > MAX_SOURCE_MAP_BYTES {
        return None;
    }
    let mut blob = vec![0_u8; total_len];
    mem.read_exact(addr, &mut blob)?;
    Some(blob)
}

const fn is_plausible_heap_ptr(addr: u64) -> bool {
    addr >= 0x10000 && addr < 0x0001_0000_0000_0000 && addr.trailing_zeros() >= 3
}

fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(off..off + 4)?.try_into().ok()?))
}

fn read_u64_le(buf: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(buf.get(off..off + 8)?.try_into().ok()?))
}
