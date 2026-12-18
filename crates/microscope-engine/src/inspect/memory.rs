//! Logical memory reads over [`InspectionOps`] that keep software breakpoints transparent.
//!
//! Reads unmask installed `0xcc` traps with their saved original bytes.

use std::collections::BTreeMap;

use nix::unistd::Pid;

use crate::backend::linux::native::InspectionOps;
use crate::backend::linux::trap::Trap;
use crate::backend::linux::{
    BreakpointSite, LinuxError, MAX_LOGICAL_MEMORY_READ, MAX_PUBLIC_MEMORY_READ, backend_error,
};
use crate::protocol::{ProcessId, StopId};
use crate::unwind::MemoryReader;
use crate::{
    Error, MemoryRead, MemoryReadCompletion, MemoryReadUnavailableReason, Result, VirtualAddress,
};

use super::TargetView;

pub fn read_memory<P: InspectionOps>(
    view: &TargetView<'_, P>,
    requested_process: ProcessId,
    stop_id: StopId,
    address: VirtualAddress,
    byte_count: u64,
) -> Result<MemoryRead> {
    if byte_count > MAX_PUBLIC_MEMORY_READ {
        return Err(Error::MemoryReadTooLarge {
            requested: byte_count,
            maximum: MAX_PUBLIC_MEMORY_READ,
        });
    }

    address
        .get()
        .checked_add(byte_count)
        .ok_or(Error::AddressOverflow)?;
    let size = usize::try_from(byte_count)
        .map_err(|_| Error::internal("a bounded memory read size fits usize"))?;
    let process = view.process()?;
    process.validate_process(requested_process)?;
    let stop = process.validate_public_stop(Some(stop_id))?;
    let pid = stop.reader();

    let read = read_logical_memory(view.ptrace, pid, process.breakpoints, address, size)?;
    Ok(MemoryRead {
        revision: view.revision,
        stop_id,
        target: view.main.image.target(),
        address,
        requested: byte_count,
        bytes: read.bytes.into(),
        completion: read.completion,
    })
}

pub struct PtraceMemory<'a> {
    pub ptrace: &'a dyn InspectionOps,
    pub pid: Pid,
}

pub struct LogicalMemoryRead {
    pub bytes: Vec<u8>,
    pub completion: MemoryReadCompletion,
}

pub enum MemoryAccessError {
    Inaccessible,

    /// A word-aligned read hit a boundary (such as a core dump's file-backed end) where only
    /// the leading `readable` bytes are valid.
    Partial {
        word: u64,
        readable: usize,
    },
    Fatal(Error),
}

pub fn read_logical_memory(
    ptrace: &impl InspectionOps,
    pid: Pid,
    breakpoints: &BTreeMap<VirtualAddress, BreakpointSite>,
    address: VirtualAddress,
    size: usize,
) -> Result<LogicalMemoryRead> {
    read_logical_memory_with(address, size, breakpoints, |current| {
        ptrace.read_memory_word(pid, current)
    })
}

pub fn read_logical_block(
    ptrace: &impl InspectionOps,
    pid: Pid,
    breakpoints: &BTreeMap<VirtualAddress, BreakpointSite>,
    address: VirtualAddress,
    size: usize,
) -> Result<LogicalMemoryRead> {
    let _end = address
        .get()
        .checked_add(u64::try_from(size).map_err(|_| Error::AddressOverflow)?)
        .ok_or(Error::AddressOverflow)?;
    if let Some(mut bytes) = ptrace.read_block(pid, address.get(), size) {
        debug_assert_eq!(
            bytes.len(),
            size,
            "a block read at {address} gave {} of {size} bytes",
            bytes.len()
        );
        unmask_traps(address, &mut bytes, breakpoints)?;

        check_traps_hidden(address, &bytes, breakpoints);
        return Ok(LogicalMemoryRead {
            bytes,
            completion: MemoryReadCompletion::Complete,
        });
    }

    let mut bytes = Vec::with_capacity(size);
    while bytes.len() < size {
        let next = address.get() + bytes.len() as u64;
        let chunk = (size - bytes.len()).min(MAX_LOGICAL_MEMORY_READ);
        let read = read_logical_memory(ptrace, pid, breakpoints, VirtualAddress::new(next), chunk)?;
        bytes.extend_from_slice(&read.bytes);
        if let MemoryReadCompletion::Incomplete { .. } = read.completion {
            return Ok(LogicalMemoryRead {
                bytes,
                completion: read.completion,
            });
        }
    }

    Ok(LogicalMemoryRead {
        bytes,
        completion: MemoryReadCompletion::Complete,
    })
}

fn offset_within(offset: u64) -> Result<usize> {
    usize::try_from(offset).map_err(|_| Error::internal("a byte offset within a read fits usize"))
}

pub fn read_logical_memory_with(
    address: VirtualAddress,
    size: usize,
    breakpoints: &BTreeMap<VirtualAddress, BreakpointSite>,
    mut read_word: impl FnMut(u64) -> std::result::Result<u64, MemoryAccessError>,
) -> Result<LogicalMemoryRead> {
    if size > MAX_LOGICAL_MEMORY_READ {
        return Err(backend_error(LinuxError::MemoryReadTooLarge {
            size,
            maximum: MAX_LOGICAL_MEMORY_READ,
        }));
    }

    if size == 0 {
        return Ok(LogicalMemoryRead {
            bytes: Vec::new(),
            completion: MemoryReadCompletion::Complete,
        });
    }

    let end = address
        .get()
        .checked_add(size as u64)
        .ok_or(Error::AddressOverflow)?;
    let mut bytes = Vec::with_capacity(size);
    let word_size = u64::from(u64::BITS / 8);
    let mut current = address.get() & !(word_size - 1);

    while current < end {
        let (mut word, readable) = match read_word(current) {
            Ok(word) => (word.to_le_bytes(), word_size),
            Err(MemoryAccessError::Partial { word, readable }) => (
                word.to_le_bytes(),
                u64::try_from(readable).unwrap_or(u64::MAX).min(word_size),
            ),
            Err(MemoryAccessError::Inaccessible) => (0_u64.to_le_bytes(), 0),
            Err(MemoryAccessError::Fatal(error)) => return Err(error),
        };

        unmask_traps(VirtualAddress::new(current), &mut word, breakpoints)?;

        let readable_end = current.saturating_add(readable);
        let selected_start = address.get().max(current);
        let selected_end = end.min(readable_end);

        if selected_start < selected_end {
            let start = offset_within(selected_start - current)?;
            let stop = offset_within(selected_end - current)?;
            let selected = word
                .get(start..stop)
                .ok_or_else(|| Error::internal("a read's selection lies in its word"))?;
            bytes.extend_from_slice(selected);
        }

        if readable < word_size && readable_end < end {
            return Ok(LogicalMemoryRead {
                completion: MemoryReadCompletion::Incomplete {
                    next_address: VirtualAddress::new(address.get().max(readable_end)),
                    reason: MemoryReadUnavailableReason::Inaccessible,
                },
                bytes,
            });
        }

        if current.saturating_add(word_size) >= end {
            break;
        }

        current = current
            .checked_add(word_size)
            .ok_or(Error::AddressOverflow)?;
    }

    check_traps_hidden(address, &bytes, breakpoints);
    Ok(LogicalMemoryRead {
        bytes,
        completion: MemoryReadCompletion::Complete,
    })
}

fn unmask_traps(
    address: VirtualAddress,
    bytes: &mut [u8],
    breakpoints: &BTreeMap<VirtualAddress, BreakpointSite>,
) -> Result<()> {
    if bytes.is_empty() {
        return Ok(());
    }

    let start = address.get();
    let end = start.saturating_add(bytes.len() as u64);
    let search_start = VirtualAddress::new(start.saturating_sub(3));
    for (&site_address, site) in breakpoints.range(search_start..VirtualAddress::new(end)) {
        if site.trap != Trap::Installed {
            continue;
        }
        for (idx, &original) in site.saved.as_slice().iter().enumerate() {
            let byte_address = site_address.get().saturating_add(idx as u64);
            if (start..end).contains(&byte_address) {
                let offset = offset_within(byte_address - start)?;
                *bytes
                    .get_mut(offset)
                    .ok_or_else(|| Error::internal("a site in a read's range fits the buffer"))? =
                    original;
            }
        }
    }

    Ok(())
}

fn check_traps_hidden(
    address: VirtualAddress,
    bytes: &[u8],
    breakpoints: &BTreeMap<VirtualAddress, BreakpointSite>,
) {
    if !cfg!(debug_assertions) || bytes.is_empty() {
        return;
    }

    let start = address.get();
    let end = start.saturating_add(bytes.len() as u64);
    let search_start = VirtualAddress::new(start.saturating_sub(3));
    for (&site_address, site) in breakpoints.range(search_start..VirtualAddress::new(end)) {
        if site.trap != Trap::Installed {
            continue;
        }
        for (idx, &original) in site.saved.as_slice().iter().enumerate() {
            let byte_address = site_address.get().saturating_add(idx as u64);
            if (start..end).contains(&byte_address) {
                let offset = usize::try_from(byte_address - start).unwrap_or(usize::MAX);
                if let Some(&byte) = bytes.get(offset) {
                    debug_assert_eq!(
                        byte, original,
                        "a read at {address} shows the trap installed at {site_address}"
                    );
                }
            }
        }
    }
}

impl MemoryReader for PtraceMemory<'_> {
    fn read_u64(&mut self, address: VirtualAddress) -> Option<u64> {
        self.ptrace.read_word(self.pid, address.get()).ok()
    }
}

#[cfg(test)]
mod saved_trap_tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::arch::SavedTrap;

    #[test]
    fn unmasks_four_byte_arm64_trap_across_partial_reads() {
        let mut word_bytes = [0x10_u8, 0x11, 0x12, 0x13, 0x00, 0x00, 0x20, 0xd4];
        let mut breakpoints = BTreeMap::new();
        breakpoints.insert(
            VirtualAddress::new(0x1004),
            BreakpointSite {
                saved: SavedTrap::from_bytes_4([0xaa, 0xbb, 0xcc, 0xdd]),
                trap: Trap::Installed,
                owners: BTreeSet::new(),
            },
        );

        let full = read_logical_memory_with(VirtualAddress::new(0x1000), 8, &breakpoints, |addr| {
            assert_eq!(addr, 0x1000);
            Ok(u64::from_le_bytes(word_bytes))
        })
        .expect("full read");
        assert_eq!(
            full.bytes,
            vec![0x10, 0x11, 0x12, 0x13, 0xaa, 0xbb, 0xcc, 0xdd]
        );

        // Partial read starting in the middle of the 4-byte trap (0x1006..0x1008).
        let mid = read_logical_memory_with(VirtualAddress::new(0x1006), 2, &breakpoints, |_| {
            Ok(u64::from_le_bytes(word_bytes))
        })
        .expect("mid read");
        assert_eq!(mid.bytes, vec![0xcc, 0xdd]);

        // Unmasking directly on a misaligned buffer slice ending inside the trap.
        word_bytes[4..8].copy_from_slice(&SavedTrap::AARCH64_TRAP.bytes);
        let mut slice = word_bytes[2..6].to_vec();
        unmask_traps(VirtualAddress::new(0x1002), &mut slice, &breakpoints).expect("unmask");
        assert_eq!(slice, vec![0x12, 0x13, 0xaa, 0xbb]);
    }
}
