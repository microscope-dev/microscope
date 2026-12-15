#![allow(unsafe_code, reason = "perf ring buffers are shared atomic memory")]

use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};

pub const DATA_HEAD: usize = 1024;

pub const DATA_TAIL: usize = 1032;

pub const HEAP_DATA: usize = DATA_TAIL + 8;

#[derive(Debug)]
pub struct RingMemory {
    base: NonNull<u8>,
    data: usize,
    size: usize,
    owner: Owner,
    untrusted: u64,
}

#[derive(Debug)]
enum Owner {
    #[cfg(target_os = "linux")]
    Mapping {
        length: usize,
    },
    Heap(NonNull<[AtomicU64]>),
}

#[expect(
    clippy::non_send_fields_in_send_ty,
    reason = "the owner's pointer is the ring's own memory, as `base` is"
)]
// SAFETY: the memory belongs to the ring alone, and every access to it
// from this side goes through `&mut self`.
unsafe impl Send for RingMemory {}

impl RingMemory {
    /// Wraps a `perf_event` mmap region of `length` bytes (`data` metadata bytes + `size` data bytes).
    ///
    /// # Safety
    /// `base` must point to a valid `MAP_SHARED` `perf_event` mapping of `length` bytes where
    /// `data + size == length`, `data >= DATA_TAIL + 8`, `size` is a non-zero power of two, and
    /// ownership of unmapping `base` transfers uniquely to this `RingMemory`.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub const unsafe fn from_mapping(
        base: NonNull<u8>,
        data: usize,
        size: usize,
        length: usize,
    ) -> Self {
        Self {
            base,
            data,
            size,
            owner: Owner::Mapping { length },
            untrusted: 0,
        }
    }

    #[doc(hidden)]
    #[must_use]
    pub fn heap(size: usize) -> (Self, NonNull<u8>) {
        assert!(size.is_power_of_two(), "a ring holds a power of two");
        let words = (HEAP_DATA + size).div_ceil(8);
        let block: Box<[AtomicU64]> = (0..words).map(|_| AtomicU64::new(0)).collect();
        let block = NonNull::from(Box::leak(block));
        let base = block.cast::<u8>();
        let memory = Self {
            base,
            data: HEAP_DATA,
            size,
            owner: Owner::Heap(block),
            untrusted: 0,
        };

        (memory, base)
    }

    #[must_use]
    pub const fn size(&self) -> usize {
        self.size
    }

    #[expect(
        clippy::cast_ptr_alignment,
        reason = "the metadata is page or word aligned, and its words at multiples of eight"
    )]
    const fn word(&self, offset: usize) -> &AtomicU64 {
        // SAFETY: the metadata is the ring's for its life, the word is
        // aligned, and the kernel accesses it atomically too.
        unsafe { AtomicU64::from_ptr(self.base.as_ptr().add(offset).cast::<u64>()) }
    }

    #[must_use]
    pub fn unread(&self) -> u64 {
        let head = self.word(DATA_HEAD).load(Ordering::Acquire);
        head.wrapping_sub(self.word(DATA_TAIL).load(Ordering::Relaxed))
    }

    pub fn drain(&mut self, out: &mut Vec<u8>) -> usize {
        let head = self.word(DATA_HEAD).load(Ordering::Acquire);
        let tail = self.word(DATA_TAIL).load(Ordering::Relaxed);
        let size = self.size;
        let available = usize::try_from(head.wrapping_sub(tail)).unwrap_or(usize::MAX);
        if available == 0 {
            return 0;
        }

        if available > size {
            // The kernel lapped `data_tail` or reported an impossible span; discard rather than
            // reading torn bytes and advance `data_tail` to resync.
            self.untrusted += 1;
            self.word(DATA_TAIL).store(head, Ordering::Release);
            return 0;
        }

        let Ok(start) = usize::try_from(tail % size as u64) else {
            return 0;
        };

        let first = available.min(size - start);
        out.reserve(available);

        // SAFETY: [tail, head) lies inside the data, which the kernel does
        // not write until the tail passes it; the destination has the
        // capacity just reserved, and the two never overlap.
        unsafe {
            let data = self.base.as_ptr().add(self.data);
            let destination = out.as_mut_ptr().add(out.len());
            std::ptr::copy_nonoverlapping(data.add(start), destination, first);
            std::ptr::copy_nonoverlapping(data, destination.add(first), available - first);
            out.set_len(out.len() + available);
        }

        self.word(DATA_TAIL).store(head, Ordering::Release);
        available
    }

    #[must_use]
    pub const fn untrusted(&self) -> u64 {
        self.untrusted
    }
}

impl Drop for RingMemory {
    fn drop(&mut self) {
        match self.owner {
            // SAFETY: the mapping was made with this address and length
            // and is unmapped once, here.
            #[cfg(target_os = "linux")]
            Owner::Mapping { length } => unsafe {
                nix::libc::munmap(self.base.as_ptr().cast(), length);
            },
            // SAFETY: the block was leaked from a box and is taken back
            // once, here.
            Owner::Heap(block) => unsafe {
                drop(Box::from_raw(block.as_ptr()));
            },
        }
    }
}
