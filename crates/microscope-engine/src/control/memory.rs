//! Logical memory writes over `ptrace` that keep software breakpoints transparent.
//!
//! Writes update `BreakpointSite::saved` without clobbering active traps in target memory.
//! Logical memory reads live in [`crate::inspect::memory`].

use std::collections::{BTreeMap, BTreeSet};

use crate::{Error, Result, VirtualAddress};

#[cfg(test)]
pub(crate) use crate::inspect::memory::read_logical_memory_with;
pub use crate::inspect::memory::{MemoryAccessError, read_logical_block, read_logical_memory};

use super::trap::{Lift, Trap};
use super::{BREAKPOINT_OPCODE, BreakpointOwner, BreakpointSite, TargetError, backend_error};

/// For any byte covered by an installed trap, the new value is recorded in `original_byte`
/// only after `write_word` succeeds, so a failed write never desyncs breakpoint state.
pub fn write_logical_memory_with(
    sites: &mut BTreeMap<VirtualAddress, BreakpointSite>,
    address: VirtualAddress,
    bytes: &[u8],
    mut read_word: impl FnMut(u64) -> Result<u64>,
    mut write_word: impl FnMut(u64, u64) -> Result<()>,
) -> Result<u64> {
    const WORD: u64 = 8;

    let length = bytes.len() as u64;
    let end = address
        .get()
        .checked_add(length)
        .ok_or(Error::AddressOverflow)?;
    let mut word = address.get() & !(WORD - 1);
    let mut written = 0;

    while word < end {
        let Ok(current) = read_word(word) else {
            break;
        };

        let mut physical = current.to_ne_bytes();
        let mut saved = Vec::new();
        let mut count = 0;

        for (offset, byte) in physical.iter_mut().enumerate() {
            let target = word + offset as u64;
            if !(address.get()..end).contains(&target) {
                continue;
            }

            let user = usize::try_from(target - address.get())
                .ok()
                .and_then(|offset| bytes.get(offset))
                .copied()
                .ok_or_else(|| Error::internal("a write covers the bytes it stores"))?;
            count += 1;

            let covering = sites
                .range(VirtualAddress::new(target.saturating_sub(3))..=VirtualAddress::new(target))
                .find(|&(&site_addr, site)| {
                    target < site_addr.get().saturating_add(site.saved.len_u64())
                });
            match covering {
                Some((&site_addr, site)) => {
                    let byte_idx = usize::try_from(target - site_addr.get()).unwrap_or(0);
                    saved.push((site_addr, byte_idx, user));
                    if site.trap != Trap::Installed {
                        *byte = user;
                    }
                }
                None => *byte = user,
            }
        }

        if write_word(word, u64::from_ne_bytes(physical)).is_err() {
            break;
        }

        for (site_addr, byte_idx, byte) in saved {
            if let Some(site) = sites.get_mut(&site_addr) {
                site.saved.set_byte(byte_idx, byte);
            }
        }

        written += count;
        let Some(next) = word.checked_add(WORD) else {
            break;
        };
        word = next;
    }

    if written == 0 && length != 0 {
        return Err(Error::MemoryNotWritable(address));
    }

    Ok(written)
}

pub fn install_site(
    sites: &mut BTreeMap<VirtualAddress, BreakpointSite>,
    address: VirtualAddress,
    owner: BreakpointOwner,
    read_word: impl FnOnce(u64) -> Result<u64>,
    write_word: impl FnOnce(u64, u64) -> Result<()>,
) -> Result<()> {
    if let Some(site) = sites.get_mut(&address) {
        site.owners.insert(owner);
        return Ok(());
    }

    let original_byte = patch_byte_checked(address, BREAKPOINT_OPCODE, read_word, write_word)?;
    sites.insert(
        address,
        BreakpointSite {
            saved: crate::arch::SavedTrap::from_byte(original_byte),
            trap: Trap::Installed,
            owners: BTreeSet::from([owner]),
        },
    );

    Ok(())
}

pub fn lift_site(
    sites: &mut BTreeMap<VirtualAddress, BreakpointSite>,
    address: VirtualAddress,
    lift: Lift,
    read_word: impl FnOnce(u64) -> Result<u64>,
    write_word: impl FnOnce(u64, u64) -> Result<()>,
) -> Result<()> {
    let site = sites
        .get_mut(&address)
        .ok_or_else(|| Error::internal("a breakpoint site is known"))?;
    if site.trap != Trap::Installed {
        return Ok(());
    }

    patch_byte(address, site.saved.first_byte(), read_word, write_word)?;
    site.trap = Trap::Lifted(lift);
    Ok(())
}

pub fn reinstall_site(
    sites: &mut BTreeMap<VirtualAddress, BreakpointSite>,
    address: VirtualAddress,
    read_word: impl FnOnce(u64) -> Result<u64>,
    write_word: impl FnOnce(u64, u64) -> Result<()>,
) -> Result<()> {
    let site = sites
        .get_mut(&address)
        .ok_or_else(|| Error::internal("a breakpoint site is known"))?;
    if site.trap == Trap::Installed {
        return Ok(());
    }

    patch_byte(address, BREAKPOINT_OPCODE, read_word, write_word)?;
    site.trap = Trap::Installed;
    Ok(())
}

pub fn remove_site(
    sites: &mut BTreeMap<VirtualAddress, BreakpointSite>,
    address: VirtualAddress,
    read_word: impl FnOnce(u64) -> Result<u64>,
    write_word: impl FnOnce(u64, u64) -> Result<()>,
) -> Result<BreakpointSite> {
    let site = sites
        .get(&address)
        .ok_or_else(|| Error::internal("a breakpoint site is known"))?;
    if site.trap == Trap::Installed {
        patch_byte(address, site.saved.first_byte(), read_word, write_word)?;
    }

    sites
        .remove(&address)
        .ok_or_else(|| Error::internal("a breakpoint site is known"))
}

pub fn remove_site_owner(
    sites: &mut BTreeMap<VirtualAddress, BreakpointSite>,
    address: VirtualAddress,
    owner: BreakpointOwner,
    remove: impl FnOnce(&mut BTreeMap<VirtualAddress, BreakpointSite>) -> Result<BreakpointSite>,
) -> Result<Option<BreakpointSite>> {
    let site = sites
        .get_mut(&address)
        .ok_or_else(|| backend_error(TargetError::BreakpointSiteMissing(address)))?;
    if !site.owners.contains(&owner) {
        return Err(backend_error(TargetError::BreakpointOwnerMissing(address)));
    }

    if site.owners.len() > 1 {
        let removed = site.owners.remove(&owner);
        debug_assert!(
            removed,
            "{owner:?} owned the site at {address}, then did not"
        );
        return Ok(None);
    }

    remove(sites).map(Some)
}

pub const fn holding_word(address: u64) -> (u64, WordByte) {
    (address & !7, WordByte((address & 7) as usize))
}

#[derive(Debug, Clone, Copy)]
pub struct WordByte(usize);

impl WordByte {
    pub const fn get(self) -> usize {
        self.0
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "holding_word masks offsets below eight"
    )]
    pub fn of(self, bytes: &mut [u8; 8]) -> &mut u8 {
        debug_assert!(self.0 < 8, "byte {} of a word", self.0);
        &mut bytes[self.0]
    }
}

pub fn patch_byte(
    address: VirtualAddress,
    byte: u8,
    read_word: impl FnOnce(u64) -> Result<u64>,
    write_word: impl FnOnce(u64, u64) -> Result<()>,
) -> Result<u8> {
    let (word, offset) = holding_word(address.get());
    let mut bytes = read_word(word)?.to_ne_bytes();
    let original = std::mem::replace(offset.of(&mut bytes), byte);
    write_word(word, u64::from_ne_bytes(bytes))?;
    Ok(original)
}

fn patch_byte_checked(
    address: VirtualAddress,
    byte: u8,
    read_word: impl FnOnce(u64) -> Result<u64>,
    write_word: impl FnOnce(u64, u64) -> Result<()>,
) -> Result<u8> {
    let (word, offset) = holding_word(address.get());
    let mut bytes = read_word(word)?.to_ne_bytes();
    let original = *offset.of(&mut bytes);
    if byte == BREAKPOINT_OPCODE && original == BREAKPOINT_OPCODE {
        return Err(Error::RuntimeAgent(
            format!(
                "refusing to install breakpoint at {address}: target memory already contains \
                 a trap opcode (0x{BREAKPOINT_OPCODE:02x}); a previous debugger may have left \
                 an orphaned breakpoint"
            )
            .into(),
        ));
    }
    *offset.of(&mut bytes) = byte;
    write_word(word, u64::from_ne_bytes(bytes))?;
    Ok(original)
}

#[cfg(test)]
mod tests;
