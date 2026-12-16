//! Paged, multi-frame columnar section encoder and decoder (`SectionWriter`,
//! `SectionReader`) with per-page key-range pruning, `zstd` compression, and
//! `DecodeBudget` memory accounting.

use std::borrow::Cow;

use zerocopy::little_endian::{I64, U16, U32};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

use super::{GROUP_ENTRY_LEN, MAX_PAGE_RAW_BYTES, ObjectError, PAGE_ENTRY_LEN, SECTION_HEADER_LEN};

pub const WHOLE_SECTION_GROUP: u16 = u16::MAX;
pub const NO_KEY_COLUMN: u8 = u8::MAX;
pub const SECTION_FLAG_PAGED: u8 = 1;
pub(super) const DENSE_KEY_LIMIT: usize = 1 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Coding {
    Constant = 0,
    Bytes = 1,
    Words = 2,
    VarintPlain = 3,
    VarintDelta = 4,
    VarintDeltaByKey = 5,
    VarintRelative = 6,
    DictVarint = 7,
    Binned2b = 8,
    BpTree = 9,
    SparseHistogram40 = 10,
    NonZeroBitmap = 11,
}

impl Coding {
    #[must_use]
    pub const fn from_number(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Constant),
            1 => Some(Self::Bytes),
            2 => Some(Self::Words),
            3 => Some(Self::VarintPlain),
            4 => Some(Self::VarintDelta),
            5 => Some(Self::VarintDeltaByKey),
            6 => Some(Self::VarintRelative),
            7 => Some(Self::DictVarint),
            8 => Some(Self::Binned2b),
            9 => Some(Self::BpTree),
            10 => Some(Self::SparseHistogram40),
            11 => Some(Self::NonZeroBitmap),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Codec {
    Raw = 0,
    Zstd = 1,
}

impl Codec {
    #[must_use]
    pub const fn from_number(value: u8) -> Option<Self> {
        match value {
            0 => Some(Self::Raw),
            1 => Some(Self::Zstd),
            _ => None,
        }
    }
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct SectionHeader {
    pub kind: U16,
    pub version: u8,
    pub time_unit: u8,
    pub flags: u8,
    pub reserved: u8,
    pub page_count: U16,
    pub rows: U32,
    pub uncompressed_len: U32,
    pub base_time: I64,
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct PageEntry {
    pub min_key: I64,
    pub max_key: I64,
    pub stored_len: U32,
    pub uncompressed_len: U32,
    pub rows: U32,
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct GroupEntry {
    pub abi: u8,
    pub argument: u8,
    pub number: U16,
    pub rows: U32,
}

const _: () = assert!(size_of::<SectionHeader>() == SECTION_HEADER_LEN);
const _: () = assert!(size_of::<PageEntry>() == PAGE_ENTRY_LEN);
const _: () = assert!(size_of::<GroupEntry>() == GROUP_ENTRY_LEN);

mod encodings;
mod zstd;
pub use encodings::*;

pub fn compress_stream(raw: &[u8], zstd_level: i32) -> Result<(Codec, Vec<u8>), ObjectError> {
    if raw.len() < 32 {
        return Ok((Codec::Raw, raw.to_vec()));
    }

    let compressed = zstd::compress(raw, zstd_level)?;
    if compressed.len() < raw.len() {
        Ok((Codec::Zstd, compressed))
    } else {
        Ok((Codec::Raw, raw.to_vec()))
    }
}

/// Tracks live decompressed and materialized bytes across an object decode
/// (`release` frees page temporaries between pages) to bound peak memory
/// against crafted or zip-bomb inputs.
#[derive(Debug)]
pub struct DecodeBudget {
    limit: usize,
    remaining: std::cell::Cell<usize>,
}

impl DecodeBudget {
    #[must_use]
    pub const fn new(limit: usize) -> Self {
        Self {
            limit,
            remaining: std::cell::Cell::new(limit),
        }
    }

    #[must_use]
    pub const fn remaining(&self) -> usize {
        self.remaining.get()
    }

    pub fn take(&self, bytes: usize) -> Result<(), ObjectError> {
        let next = self
            .remaining
            .get()
            .checked_sub(bytes)
            .ok_or(ObjectError::OverBudget)?;
        self.remaining.set(next);
        Ok(())
    }

    pub fn release(&self, bytes: usize) {
        let next = self.remaining.get().saturating_add(bytes).min(self.limit);
        self.remaining.set(next);
    }
}

fn decompress_cow_budgeted<'a>(
    codec: Codec,
    stored: &'a [u8],
    expected_len: usize,
    budget: &DecodeBudget,
) -> Result<(Cow<'a, [u8]>, usize), ObjectError> {
    if expected_len > MAX_PAGE_RAW_BYTES {
        return Err(ObjectError::Limit(
            "decompressed frame exceeds maximum size",
        ));
    }

    match codec {
        Codec::Raw => {
            if stored.len() != expected_len {
                return Err(ObjectError::Layout(
                    "raw frame length disagrees with uncompressed_len".into(),
                ));
            }
            Ok((Cow::Borrowed(stored), 0))
        }
        Codec::Zstd => {
            budget.take(expected_len)?;
            let out = match zstd::decompress(stored, expected_len) {
                Ok(v) => v,
                Err(e) => {
                    budget.release(expected_len);
                    return Err(e);
                }
            };
            if out.len() != expected_len {
                budget.release(expected_len);
                return Err(ObjectError::Layout(
                    "zstd frame length disagrees with uncompressed_len".into(),
                ));
            }
            Ok((Cow::Owned(out), expected_len))
        }
    }
}

pub fn decompress_exact_budgeted(
    codec: Codec,
    stored: &[u8],
    expected_len: usize,
    budget: &DecodeBudget,
) -> Result<Vec<u8>, ObjectError> {
    let (cow, charged) = decompress_cow_budgeted(codec, stored, expected_len, budget)?;
    if charged == 0 {
        budget.take(expected_len)?;
    }
    Ok(cow.into_owned())
}

mod column;
mod reader;
mod writer;

pub use column::{ColumnCursor, DecodedColumn};
pub use reader::{PageReader, SectionReader};
pub use writer::SectionWriter;
