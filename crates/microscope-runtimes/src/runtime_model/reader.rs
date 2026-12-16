//! Shared memory reader and synthetic [`RuntimeStop`] harness for language
//! runtimes.
//!
//! [`StopReader`] centralizes block-cached, byte-budgeted memory reads over
//! [`RuntimeStop`] + [`StopMemory`] so language runtimes do not duplicate the
//! block-copying loop or primitive integer/string decoders. [`MemoryStop`]
//! provides a reusable synthetic [`RuntimeStop`] for runtime unit tests across
//! `microscope-runtimes` and sibling language crates.

use std::collections::BTreeMap;
use std::sync::Arc;

use microscope_core::{LoadBias, ThreadId, VirtualAddress};

use super::{ReportedLocals, RuntimeStop, StopMemory, TargetThreadId};

/// Budgeted, block-cached memory reader over a [`RuntimeStop`].
#[derive(Clone, Copy)]
pub struct StopReader<'a> {
    pub stop: &'a dyn RuntimeStop,
    pub blocks: Option<&'a StopMemory>,
    pub charge: Option<&'a dyn Fn(usize) -> Result<(), Arc<str>>>,
}

impl<'a> StopReader<'a> {
    #[must_use]
    pub fn new(stop: &'a dyn RuntimeStop) -> Self {
        Self {
            stop,
            blocks: stop.memory(),
            charge: None,
        }
    }

    #[must_use]
    pub const fn with_blocks(stop: &'a dyn RuntimeStop, blocks: Option<&'a StopMemory>) -> Self {
        Self {
            stop,
            blocks,
            charge: None,
        }
    }

    #[must_use]
    pub const fn with_charge(
        stop: &'a dyn RuntimeStop,
        blocks: Option<&'a StopMemory>,
        charge: Option<&'a dyn Fn(usize) -> Result<(), Arc<str>>>,
    ) -> Self {
        Self {
            stop,
            blocks,
            charge,
        }
    }

    /// Reads `bytes.len()` bytes starting at `address` using the block cache
    /// when available, charging any budget callback before touching target
    /// memory. Returns `Ok(false)` if the memory is unreadable.
    pub fn read_some(&self, address: VirtualAddress, bytes: &mut [u8]) -> Result<bool, Arc<str>> {
        let length = bytes.len() as u64;
        if let Some(blocks) = self.blocks
            && length <= blocks.block() as u64
            && address.get().checked_add(length).is_some()
        {
            let mut done = 0;

            while let Some(rest) = bytes.get_mut(done..)
                && !rest.is_empty()
            {
                let copied = blocks.copy(address.get() + done as u64, rest, |start, block| {
                    if let Some(charge) = self.charge {
                        charge(block.len())?;
                    }
                    Ok::<_, Arc<str>>(self.stop.read(start, block))
                })?;
                match copied {
                    Some(copied) if copied > 0 => {
                        debug_assert!(
                            copied <= rest.len(),
                            "the block cache copied {copied} bytes into {} at virtual {address:#x}",
                            rest.len(),
                        );
                        done += copied;
                    }
                    _ => break,
                }
            }

            if done == bytes.len() {
                return Ok(true);
            }
        }

        if let Some(charge) = self.charge {
            charge(bytes.len())?;
        }

        Ok(self.stop.read(address, bytes))
    }

    /// Reads `bytes.len()` bytes starting at `address`, returning an error
    /// naming `address` if the read fails.
    pub fn read_exact(&self, address: VirtualAddress, bytes: &mut [u8]) -> Result<(), Arc<str>> {
        self.read_some(address, bytes)?
            .then_some(())
            .ok_or_else(|| format!("the memory at {address:#x} is unreadable").into())
    }

    /// Reads `length` bytes into a new vector.
    pub fn bytes(&self, address: VirtualAddress, length: u64) -> Result<Vec<u8>, Arc<str>> {
        let len = usize::try_from(length)
            .map_err(|_| format!("the memory at {address:#x} is unreadable"))?;
        let mut bytes = vec![0; len];
        self.read_exact(address, &mut bytes)?;
        Ok(bytes)
    }

    pub fn u8(&self, address: VirtualAddress) -> Result<u8, Arc<str>> {
        let mut bytes = [0; 1];
        self.read_exact(address, &mut bytes)?;
        Ok(bytes[0])
    }

    pub fn u16(&self, address: VirtualAddress) -> Result<u16, Arc<str>> {
        let mut bytes = [0; 2];
        self.read_exact(address, &mut bytes)?;
        Ok(u16::from_le_bytes(bytes))
    }

    pub fn u32(&self, address: VirtualAddress) -> Result<u32, Arc<str>> {
        let mut bytes = [0; 4];
        self.read_exact(address, &mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }

    pub fn u64(&self, address: VirtualAddress) -> Result<u64, Arc<str>> {
        let mut bytes = [0; 8];
        self.read_exact(address, &mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    pub fn i32(&self, address: VirtualAddress) -> Result<i32, Arc<str>> {
        let mut bytes = [0; 4];
        self.read_exact(address, &mut bytes)?;
        Ok(i32::from_le_bytes(bytes))
    }

    pub fn i64(&self, address: VirtualAddress) -> Result<i64, Arc<str>> {
        let mut bytes = [0; 8];
        self.read_exact(address, &mut bytes)?;
        Ok(i64::from_le_bytes(bytes))
    }

    /// Reads an unsigned little-endian integer of 1, 2, 4, or 8 bytes.
    pub fn unsigned(&self, address: VirtualAddress, size: u64) -> Result<u64, Arc<str>> {
        match size {
            1 => self.u8(address).map(u64::from),
            2 => self.u16(address).map(u64::from),
            4 => self.u32(address).map(u64::from),
            8 => self.u64(address),
            other => Err(format!("unsupported integer width {other} at {address:#x}").into()),
        }
    }
}

/// Synthetic in-memory [`RuntimeStop`] for unit tests across runtimes.
#[derive(Debug, Default)]
pub struct MemoryStop {
    pub bytes: BTreeMap<u64, u8>,
    pub sections: Vec<(u64, Vec<u8>)>,
    pub threads: BTreeMap<ThreadId, u64>,
    pub instructions: BTreeMap<ThreadId, VirtualAddress>,
    pub target_ids: BTreeMap<ThreadId, TargetThreadId>,
    pub main_thread: Option<ThreadId>,
    pub load_bias: LoadBias,
    pub task_sets: Vec<u64>,
    pub futexes: BTreeMap<ThreadId, u64>,
    pub reported: BTreeMap<VirtualAddress, ReportedLocals>,
    pub memory: Option<StopMemory>,
    pub runs: bool,
}

impl MemoryStop {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn byte(&mut self, address: u64, value: u8) {
        self.write_u8(address, value);
    }

    pub fn bytes(&mut self, address: u64, data: &[u8]) {
        self.write_bytes(address, data);
    }

    pub fn word(&mut self, address: u64, value: u64) {
        self.write_u64(address, value);
    }

    pub fn write(&mut self, address: u64, value: u64, size: usize) {
        self.write_le(address, value, size);
    }

    pub fn write_bytes(&mut self, address: u64, data: &[u8]) {
        for (index, &byte) in data.iter().enumerate() {
            if let Some(at) = address.checked_add(index as u64) {
                self.bytes.insert(at, byte);
            }
        }
    }

    pub fn write_le(&mut self, address: u64, value: u64, size: usize) {
        let raw = value.to_le_bytes();
        let slice = raw.get(..size.min(raw.len())).unwrap_or(&raw);
        self.write_bytes(address, slice);
    }

    pub fn write_u8(&mut self, address: u64, value: u8) {
        self.bytes.insert(address, value);
    }

    pub fn write_u16(&mut self, address: u64, value: u16) {
        self.write_bytes(address, &value.to_le_bytes());
    }

    pub fn write_u32(&mut self, address: u64, value: u32) {
        self.write_bytes(address, &value.to_le_bytes());
    }

    pub fn write_u64(&mut self, address: u64, value: u64) {
        self.write_bytes(address, &value.to_le_bytes());
    }

    pub fn write_i32(&mut self, address: u64, value: i32) {
        self.write_bytes(address, &value.to_le_bytes());
    }

    pub fn write_i64(&mut self, address: u64, value: i64) {
        self.write_bytes(address, &value.to_le_bytes());
    }

    pub fn write_c_string(&mut self, address: u64, text: &str) {
        self.write_bytes(address, text.as_bytes());
        if let Some(end) = address.checked_add(text.len() as u64) {
            self.bytes.insert(end, 0);
        }
    }

    pub fn unmap(&mut self, address: u64, length: u64) {
        for offset in 0..length {
            if let Some(at) = address.checked_add(offset) {
                self.bytes.remove(&at);
            }
        }
    }

    fn read_byte(&self, address: u64) -> Option<u8> {
        if let Some(&byte) = self.bytes.get(&address) {
            return Some(byte);
        }
        for (start, data) in &self.sections {
            if let Some(offset) = address.checked_sub(*start)
                && let Ok(index) = usize::try_from(offset)
                && let Some(&byte) = data.get(index)
            {
                return Some(byte);
            }
        }
        None
    }
}

impl RuntimeStop for MemoryStop {
    fn reported_locals(&self, frame: VirtualAddress) -> Option<ReportedLocals> {
        self.reported.get(&frame).cloned()
    }

    fn read(&self, address: VirtualAddress, bytes: &mut [u8]) -> bool {
        for (index, slot) in bytes.iter_mut().enumerate() {
            let Some(at) = address.get().checked_add(index as u64) else {
                return false;
            };
            let Some(byte) = self.read_byte(at) else {
                return false;
            };
            *slot = byte;
        }
        true
    }

    fn thread_pointer(&self, thread: ThreadId) -> Option<u64> {
        self.threads.get(&thread).copied()
    }

    fn instruction(&self, thread: ThreadId) -> Option<VirtualAddress> {
        self.instructions.get(&thread).copied()
    }

    fn load_bias(&self) -> LoadBias {
        self.load_bias
    }

    fn threads(&self) -> Vec<ThreadId> {
        self.threads.keys().copied().collect()
    }

    fn main_thread(&self) -> Option<ThreadId> {
        self.main_thread
    }

    fn target_thread_id(&self, thread: ThreadId) -> Option<TargetThreadId> {
        self.target_ids.get(&thread).copied()
    }

    fn task_sets(&self) -> Vec<u64> {
        self.task_sets.clone()
    }

    fn blocked_futex(&self, thread: ThreadId) -> Option<u64> {
        self.futexes.get(&thread).copied()
    }

    fn memory(&self) -> Option<&StopMemory> {
        self.memory.as_ref()
    }

    fn runs(&self) -> bool {
        self.runs
    }
}
