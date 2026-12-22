//! Reads of a suspended task's memory, each block of it once.

const BLOCK: usize = 1024;

/// More than a deep stack of distinct functions needs, and few enough to search in order.
const MOST: usize = 64;

/// What has been read since the task was suspended. Nothing in it can change until the task
/// resumes, so a walk that meets the same objects again need not ask the kernel again.
#[derive(Default)]
pub struct StoppedMemory {
    blocks: Vec<(u64, Box<[u8]>)>,
    used: usize,
}

impl StoppedMemory {
    /// Forgets what was read, as the task has run since.
    pub const fn forget(&mut self) {
        self.used = 0;
    }

    /// Fills `into` from `address`: from `stack`, a copy that starts at its address, or from a
    /// block read before, or with `fetch`.
    pub fn read(
        &mut self,
        stack: (u64, &[u8]),
        address: u64,
        into: &mut [u8],
        fetch: &dyn Fn(u64, &mut [u8]) -> bool,
    ) -> bool {
        if let Some(bytes) = slice_at(stack, address, into.len()) {
            into.copy_from_slice(bytes);
            return true;
        }

        let base = address - address % BLOCK as u64;
        let fits = into.len() <= BLOCK && address - base <= (BLOCK - into.len()) as u64;
        let index = fits.then(|| {
            let mut held = self.blocks.iter().take(self.used);
            held.position(|(start, _)| *start == base)
                .or_else(|| self.fetch_block(base, fetch))
        });

        let found = index
            .flatten()
            .and_then(|index| self.blocks.get(index))
            .and_then(|(start, block)| slice_at((*start, block), address, into.len()));
        if let Some(bytes) = found {
            into.copy_from_slice(bytes);
            return true;
        }
        fetch(address, into)
    }

    fn fetch_block(&mut self, base: u64, fetch: &dyn Fn(u64, &mut [u8]) -> bool) -> Option<usize> {
        if self.used == MOST {
            return None;
        }
        if self.used == self.blocks.len() {
            self.blocks.push((0, vec![0; BLOCK].into()));
        }

        let (start, block) = self.blocks.get_mut(self.used)?;
        if !fetch(base, block) {
            return None;
        }
        *start = base;
        self.used += 1;
        Some(self.used - 1)
    }
}

/// The `length` bytes at `address` of a copy that starts at `start`, if it has them all.
fn slice_at((start, bytes): (u64, &[u8]), address: u64, length: usize) -> Option<&[u8]> {
    let from = usize::try_from(address.checked_sub(start)?).ok()?;
    bytes.get(from..from.checked_add(length)?)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// Memory from 0x1000 to 0x3000, whose bytes are the low byte of their address plus `add`.
    fn memory(add: u8, asked: &RefCell<Vec<(u64, usize)>>) -> impl Fn(u64, &mut [u8]) -> bool {
        move |address, into| {
            asked.borrow_mut().push((address, into.len()));
            let whole = address >= 0x1000 && address + into.len() as u64 <= 0x3000;
            if whole {
                for (at, byte) in (address..).zip(into) {
                    *byte = at.to_le_bytes()[0].wrapping_add(add);
                }
            }
            whole
        }
    }

    #[test]
    fn a_block_is_read_once_until_the_task_runs() {
        let asked = RefCell::default();
        let mut held = StoppedMemory::default();
        let mut word = [0; 2];

        for address in [0x1010, 0x1020, 0x13fe] {
            assert!(held.read((0, &[]), address, &mut word, &memory(0, &asked)));
        }
        assert_eq!(word, [0xfe, 0xff]);
        assert_eq!(asked.take(), [(0x1000, BLOCK)]);

        held.forget();
        assert!(held.read((0, &[]), 0x1010, &mut word, &memory(1, &asked)));
        assert_eq!(word, [0x11, 0x12]);
    }

    #[test]
    fn the_copied_stack_is_not_read_again() {
        let asked = RefCell::default();
        let mut held = StoppedMemory::default();
        let mut word = [0; 2];

        assert!(held.read((0x1000, &[7, 8, 9]), 0x1001, &mut word, &memory(0, &asked)));
        assert_eq!(word, [8, 9]);
        assert!(asked.borrow().is_empty());

        // Its last byte is in the copy, and the next is not.
        assert!(held.read((0x1000, &[7, 8, 9]), 0x1002, &mut word, &memory(0, &asked)));
        assert_eq!(word, [2, 3]);
    }

    #[test]
    fn what_no_block_can_hold_is_read_alone() {
        let asked = RefCell::default();
        let mut held = StoppedMemory::default();

        let mut across = [0; 4];
        assert!(held.read((0, &[]), 0x13fe, &mut across, &memory(0, &asked)));
        assert_eq!(across, [0xfe, 0xff, 0, 1]);
        assert_eq!(asked.take(), [(0x13fe, 4)]);

        assert!(!held.read((0, &[]), 0x4000, &mut across, &memory(0, &asked)));

        let mut byte = [0];
        for block in 0..=MOST as u64 {
            let address = block * BLOCK as u64 + 5;
            assert!(
                held.read((0, &[]), address, &mut byte, &|at, into: &mut [u8]| {
                    into.fill(1);
                    at <= address
                })
            );
        }
        assert_eq!(held.blocks.len(), MOST);
    }
}
