//! Paged, multi-frame columnar section encoder and decoder (`SectionWriter`,
//! `SectionReader`) with per-page key-range pruning, `zstd` compression, and
//! `DecodeBudget` memory accounting.

use std::borrow::Cow;
use std::ops::Range;

use foldhash::HashMap;

use zerocopy::little_endian::{I64, U16, U32};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

use super::{
    EncodedSection, GROUP_ENTRY_LEN, MAX_COLUMNS, MAX_GROUPS, MAX_PAGE_RAW_BYTES, MAX_PAGES,
    MAX_TOTAL_ROWS, ObjectError, PAGE_ENTRY_LEN, SECTION_HEADER_LEN, SectionKind, TimeUnit,
};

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

struct PendingColumn {
    group: u16,
    col_id: u8,
    coding: Coding,
    key_col: u8,
    constant_val: u64,
    payload: Vec<u8>,
    bypass: Vec<u8>,
}

struct PendingFrame {
    groups: Vec<GroupEntry>,
    columns: Vec<PendingColumn>,
}

struct FinishedPage {
    min_key: i64,
    max_key: i64,
    rows: u32,
    uncompressed_len: u32,
    bytes: Vec<u8>,
}

pub struct SectionWriter {
    kind: SectionKind,
    version: u8,
    time_unit: TimeUnit,
    rows: u32,
    base_time: i64,
    zstd_level: i32,
    current_frames: Vec<PendingFrame>,
    pages: Vec<FinishedPage>,
}

impl SectionWriter {
    #[must_use]
    pub fn new(
        kind: SectionKind,
        version: u8,
        time_unit: TimeUnit,
        rows: u32,
        base_time: i64,
        zstd_level: i32,
    ) -> Self {
        Self {
            kind,
            version,
            time_unit,
            rows,
            base_time,
            zstd_level,
            current_frames: vec![PendingFrame {
                groups: Vec::new(),
                columns: Vec::new(),
            }],
            pages: Vec::new(),
        }
    }

    /// Starts a new independently compressed column frame within the current
    /// page so readers using `SectionReader::read_page_frames` can decode core
    /// columns while skipping heavier columns (e.g. syscall arguments).
    pub fn next_frame(&mut self) -> Result<(), ObjectError> {
        if self.current_frames.len() >= 16 {
            return Err(ObjectError::Limit("too many column frames in page"));
        }
        self.current_frames.push(PendingFrame {
            groups: Vec::new(),
            columns: Vec::new(),
        });
        Ok(())
    }

    pub fn add_group(
        &mut self,
        abi: u8,
        argument: u8,
        number: u16,
        rows: u32,
    ) -> Result<u16, ObjectError> {
        let frame = self
            .current_frames
            .last_mut()
            .ok_or_else(|| ObjectError::Layout("missing frame".into()))?;
        let index =
            u16::try_from(frame.groups.len()).map_err(|_| ObjectError::Limit("too many groups"))?;
        if frame.groups.len() >= MAX_GROUPS {
            return Err(ObjectError::Limit("too many groups"));
        }

        frame.groups.push(GroupEntry {
            abi,
            argument,
            number: number.into(),
            rows: rows.into(),
        });
        Ok(index)
    }

    pub fn add_constant(&mut self, group: u16, column: u8, value: u64) -> Result<(), ObjectError> {
        let frame = self
            .current_frames
            .last_mut()
            .ok_or_else(|| ObjectError::Layout("missing frame".into()))?;
        if frame.columns.len() >= MAX_COLUMNS {
            return Err(ObjectError::Limit("too many columns"));
        }
        frame.columns.push(PendingColumn {
            group,
            col_id: column,
            coding: Coding::Constant,
            key_col: NO_KEY_COLUMN,
            constant_val: value,
            payload: Vec::new(),
            bypass: Vec::new(),
        });
        Ok(())
    }

    pub fn add_column(
        &mut self,
        group: u16,
        column: u8,
        coding: Coding,
        key: u8,
        raw: &[u8],
    ) -> Result<(), ObjectError> {
        let frame = self
            .current_frames
            .last_mut()
            .ok_or_else(|| ObjectError::Layout("missing frame".into()))?;
        if frame.columns.len() >= MAX_COLUMNS {
            return Err(ObjectError::Limit("too many columns"));
        }
        if coding == Coding::Constant {
            let bytes: [u8; 8] = raw.try_into().map_err(|_| {
                ObjectError::Layout("constant column requires an 8-byte payload".into())
            })?;
            return self.add_constant(group, column, u64::from_le_bytes(bytes));
        }
        frame.columns.push(PendingColumn {
            group,
            col_id: column,
            coding,
            key_col: key,
            constant_val: 0,
            payload: raw.to_vec(),
            bypass: Vec::new(),
        });
        Ok(())
    }

    pub fn add_column_owned(
        &mut self,
        group: u16,
        column: u8,
        coding: Coding,
        key: u8,
        payload: Vec<u8>,
    ) -> Result<(), ObjectError> {
        let frame = self
            .current_frames
            .last_mut()
            .ok_or_else(|| ObjectError::Layout("missing frame".into()))?;
        if frame.columns.len() >= MAX_COLUMNS {
            return Err(ObjectError::Limit("too many columns"));
        }
        if coding == Coding::Constant {
            let bytes: [u8; 8] = payload.as_slice().try_into().map_err(|_| {
                ObjectError::Layout("constant column requires an 8-byte payload".into())
            })?;
            return self.add_constant(group, column, u64::from_le_bytes(bytes));
        }
        frame.columns.push(PendingColumn {
            group,
            col_id: column,
            coding,
            key_col: key,
            constant_val: 0,
            payload,
            bypass: Vec::new(),
        });
        Ok(())
    }

    pub fn add_binned_2b(
        &mut self,
        group: u16,
        column: u8,
        values: &[u64],
    ) -> Result<(), ObjectError> {
        let frame = self
            .current_frames
            .last_mut()
            .ok_or_else(|| ObjectError::Layout("missing frame".into()))?;
        if frame.columns.len() >= MAX_COLUMNS {
            return Err(ObjectError::Limit("too many columns"));
        }
        let (classes, mantissa) = encode_binned_2b(values);
        frame.columns.push(PendingColumn {
            group,
            col_id: column,
            coding: Coding::Binned2b,
            key_col: NO_KEY_COLUMN,
            constant_val: 0,
            payload: classes,
            bypass: mantissa,
        });
        Ok(())
    }

    pub fn add_u64_smart(
        &mut self,
        group: u16,
        column: u8,
        values: &[u64],
        delta: bool,
    ) -> Result<(), ObjectError> {
        if let Some(&first) = values.first()
            && values.iter().all(|&v| v == first)
        {
            return self.add_constant(group, column, first);
        }
        if delta {
            let encoded = encode_varints_delta(values);
            self.add_column_owned(group, column, Coding::VarintDelta, NO_KEY_COLUMN, encoded)
        } else {
            let encoded = encode_varints(values);
            self.add_column_owned(group, column, Coding::VarintPlain, NO_KEY_COLUMN, encoded)
        }
    }

    pub fn add_best_u64(
        &mut self,
        group: u16,
        column: u8,
        values: &[u64],
    ) -> Result<(), ObjectError> {
        let (coding, bytes) = pick_best_u64_coding(values);
        self.add_column_owned(group, column, coding, NO_KEY_COLUMN, bytes)
    }

    pub fn finish_page(
        &mut self,
        min_key: i64,
        max_key: i64,
        page_rows: u32,
    ) -> Result<(), ObjectError> {
        if self.pages.len() >= MAX_PAGES {
            return Err(ObjectError::Limit("too many pages in section"));
        }
        if min_key > max_key {
            return Err(ObjectError::Layout("page min_key exceeds max_key".into()));
        }

        let frames = std::mem::replace(
            &mut self.current_frames,
            vec![PendingFrame {
                groups: Vec::new(),
                columns: Vec::new(),
            }],
        );
        let (page_bytes, uncompressed_len) = encode_page_frames(&frames, self.zstd_level)?;
        self.pages.push(FinishedPage {
            min_key,
            max_key,
            rows: page_rows,
            uncompressed_len,
            bytes: page_bytes,
        });
        Ok(())
    }

    pub fn finish(self, key: u64) -> Result<EncodedSection, ObjectError> {
        if self.pages.is_empty() {
            let (page_bytes, uncompressed_len) =
                encode_page_frames(&self.current_frames, self.zstd_level)?;
            let header = SectionHeader {
                kind: (self.kind as u16).into(),
                version: self.version,
                time_unit: self.time_unit as u8,
                flags: 0,
                reserved: 0,
                page_count: 1_u16.into(),
                rows: self.rows.into(),
                uncompressed_len: uncompressed_len.into(),
                base_time: self.base_time.into(),
            };
            let mut bytes = Vec::with_capacity(SECTION_HEADER_LEN + page_bytes.len());
            bytes.extend_from_slice(header.as_bytes());
            bytes.extend_from_slice(&page_bytes);
            return Ok(EncodedSection {
                kind: self.kind,
                rows: self.rows,
                key,
                bytes,
            });
        }

        let has_trailing = self
            .current_frames
            .iter()
            .any(|f| !f.columns.is_empty() || !f.groups.is_empty());
        if has_trailing {
            return Err(ObjectError::Layout(
                "unflushed columns remaining after finish_page".into(),
            ));
        }

        self.finish_paged(key)
    }

    pub fn finish_paged(self, key: u64) -> Result<EncodedSection, ObjectError> {
        if self.pages.is_empty() {
            return Err(ObjectError::Layout("paged section has zero pages".into()));
        }
        let total_rows: u32 = self
            .pages
            .iter()
            .try_fold(0_u32, |acc, p| acc.checked_add(p.rows))
            .ok_or(ObjectError::Limit("section row count exceeds u32"))?;
        let page_count =
            u16::try_from(self.pages.len()).map_err(|_| ObjectError::Limit("too many pages"))?;

        if page_count == 1 && self.pages[0].min_key == i64::MIN && self.pages[0].max_key == i64::MAX
        {
            let page = &self.pages[0];
            let header = SectionHeader {
                kind: (self.kind as u16).into(),
                version: self.version,
                time_unit: self.time_unit as u8,
                flags: 0,
                reserved: 0,
                page_count: 1_u16.into(),
                rows: total_rows.into(),
                uncompressed_len: page.uncompressed_len.into(),
                base_time: self.base_time.into(),
            };
            let mut bytes = Vec::with_capacity(SECTION_HEADER_LEN + page.bytes.len());
            bytes.extend_from_slice(header.as_bytes());
            bytes.extend_from_slice(&page.bytes);
            return Ok(EncodedSection {
                kind: self.kind,
                rows: total_rows,
                key,
                bytes,
            });
        }

        let header = SectionHeader {
            kind: (self.kind as u16).into(),
            version: self.version,
            time_unit: self.time_unit as u8,
            flags: SECTION_FLAG_PAGED,
            reserved: 0,
            page_count: page_count.into(),
            rows: total_rows.into(),
            uncompressed_len: 0_u32.into(),
            base_time: self.base_time.into(),
        };

        let payload_len: usize = self.pages.iter().map(|p| p.bytes.len()).sum();
        let mut bytes = Vec::with_capacity(
            SECTION_HEADER_LEN + self.pages.len() * PAGE_ENTRY_LEN + payload_len,
        );
        bytes.extend_from_slice(header.as_bytes());
        for page in &self.pages {
            let stored_len = u32::try_from(page.bytes.len())
                .map_err(|_| ObjectError::Limit("page exceeds u32 length"))?;
            let entry = PageEntry {
                min_key: page.min_key.into(),
                max_key: page.max_key.into(),
                stored_len: stored_len.into(),
                uncompressed_len: page.uncompressed_len.into(),
                rows: page.rows.into(),
            };
            bytes.extend_from_slice(entry.as_bytes());
        }
        for page in self.pages {
            bytes.extend_from_slice(&page.bytes);
        }

        Ok(EncodedSection {
            kind: self.kind,
            rows: total_rows,
            key,
            bytes,
        })
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "assembles frame descriptors and optionally compresses page payloads in one pass"
)]
fn encode_page_frames(
    frames: &[PendingFrame],
    zstd_level: i32,
) -> Result<(Vec<u8>, u32), ObjectError> {
    let mut non_empty: Vec<&PendingFrame> = frames
        .iter()
        .filter(|f| !f.columns.is_empty() || !f.groups.is_empty())
        .collect();
    if non_empty.is_empty()
        && let Some(first) = frames.first()
    {
        non_empty.push(first);
    }

    let frame_count =
        u8::try_from(non_empty.len()).map_err(|_| ObjectError::Limit("too many column frames"))?;
    let mut out = Vec::with_capacity(256);
    out.push(frame_count);
    let mut total_uncompressed = 0_usize;

    for frame in non_empty {
        let payloads_len: usize = frame
            .columns
            .iter()
            .filter(|c| c.coding != Coding::Constant)
            .map(|c| c.payload.len())
            .sum();
        let bypass_len_est: usize = frame
            .columns
            .iter()
            .filter(|c| c.coding == Coding::Binned2b)
            .map(|c| c.bypass.len())
            .sum();
        let mut raw_buf = Vec::with_capacity(
            16 + frame.groups.len() * GROUP_ENTRY_LEN + frame.columns.len() * 16 + payloads_len,
        );
        write_varint(frame.groups.len() as u64, &mut raw_buf);
        raw_buf.extend_from_slice(frame.groups.as_bytes());
        write_varint(frame.columns.len() as u64, &mut raw_buf);

        // `bypass_buf` holds high-entropy `Binned2b` mantissa bits verbatim
        // outside zstd, avoiding wasted compression work on incompressible bits.
        let mut bypass_buf = Vec::with_capacity(bypass_len_est);
        for col in &frame.columns {
            let enc_group = if col.group == WHOLE_SECTION_GROUP {
                0_u64
            } else {
                u64::from(col.group) + 1
            };
            write_varint(enc_group, &mut raw_buf);
            raw_buf.push(col.col_id);
            raw_buf.push(col.coding as u8);
            raw_buf.push(col.key_col);
            if col.coding == Coding::Constant {
                write_varint(col.constant_val, &mut raw_buf);
            } else {
                write_varint(col.payload.len() as u64, &mut raw_buf);
                if col.coding == Coding::Binned2b {
                    write_varint(col.bypass.len() as u64, &mut raw_buf);
                }
            }
        }
        for col in &frame.columns {
            if col.coding != Coding::Constant {
                raw_buf.extend_from_slice(&col.payload);
                if col.coding == Coding::Binned2b {
                    bypass_buf.extend_from_slice(&col.bypass);
                }
            }
        }

        if raw_buf.len() > MAX_PAGE_RAW_BYTES || bypass_buf.len() > MAX_PAGE_RAW_BYTES {
            return Err(ObjectError::Limit(
                "encoded frame exceeds maximum page size",
            ));
        }
        total_uncompressed = total_uncompressed
            .checked_add(raw_buf.len())
            .and_then(|n| n.checked_add(bypass_buf.len()))
            .ok_or(ObjectError::Limit("page uncompressed size overflow"))?;

        if zstd_level == 0 || raw_buf.len() < 32 {
            out.reserve(32 + raw_buf.len() + bypass_buf.len());
            out.push(Codec::Raw as u8);
            write_varint(raw_buf.len() as u64, &mut out);
            write_varint(raw_buf.len() as u64, &mut out);
            write_varint(bypass_buf.len() as u64, &mut out);
            out.extend_from_slice(&raw_buf);
            out.extend_from_slice(&bypass_buf);
        } else {
            zstd::with_compressed(&raw_buf, zstd_level, |compressed| {
                if compressed.len() < raw_buf.len() {
                    out.reserve(32 + compressed.len() + bypass_buf.len());
                    out.push(Codec::Zstd as u8);
                    write_varint(compressed.len() as u64, &mut out);
                    write_varint(raw_buf.len() as u64, &mut out);
                    write_varint(bypass_buf.len() as u64, &mut out);
                    out.extend_from_slice(compressed);
                } else {
                    out.reserve(32 + raw_buf.len() + bypass_buf.len());
                    out.push(Codec::Raw as u8);
                    write_varint(raw_buf.len() as u64, &mut out);
                    write_varint(raw_buf.len() as u64, &mut out);
                    write_varint(bypass_buf.len() as u64, &mut out);
                    out.extend_from_slice(&raw_buf);
                }
                out.extend_from_slice(&bypass_buf);
            })?;
        }
    }

    let total_uncompressed_u32 = u32::try_from(total_uncompressed)
        .map_err(|_| ObjectError::Limit("page uncompressed size exceeds u32"))?;
    Ok((out, total_uncompressed_u32))
}

#[derive(Debug, Clone, Copy)]
pub struct DecodedColumn<'a> {
    pub coding: Coding,
    pub key_col: u8,
    pub constant_val: u64,
    pub data: &'a [u8],
    pub bypass: &'a [u8],
}

impl<'a> DecodedColumn<'a> {
    pub fn decode_u64(
        &self,
        count: usize,
        budget: Option<&DecodeBudget>,
    ) -> Result<Vec<u64>, ObjectError> {
        if count > MAX_TOTAL_ROWS {
            return Err(ObjectError::Limit("row count exceeds limit"));
        }
        if let Some(b) = budget {
            b.take(count.saturating_mul(size_of::<u64>()))?;
        }
        match self.coding {
            Coding::Constant => Ok(vec![self.constant_val; count]),
            Coding::VarintPlain | Coding::VarintDeltaByKey | Coding::VarintRelative => {
                decode_varints(self.data, count)
            }
            Coding::VarintDelta => {
                let mut ints = decode_varints(self.data, count)?;
                delta_decode_u64_in_place(&mut ints);
                Ok(ints)
            }
            Coding::DictVarint => decode_dict_u64_budgeted(self.data, count, budget),
            Coding::Binned2b => decode_binned_2b(self.data, self.bypass, count),
            Coding::NonZeroBitmap => decode_nonzero_u64(self.data, count),
            _ => Err(ObjectError::Layout(format!(
                "unexpected coding {:?} for u64 column",
                self.coding
            ))),
        }
    }

    pub fn decode_raw_u64(
        &self,
        count: usize,
        budget: Option<&DecodeBudget>,
    ) -> Result<Vec<u64>, ObjectError> {
        if count > MAX_TOTAL_ROWS {
            return Err(ObjectError::Limit("row count exceeds limit"));
        }
        if let Some(b) = budget {
            b.take(count.saturating_mul(size_of::<u64>()))?;
        }
        match self.coding {
            Coding::Constant => Ok(vec![self.constant_val; count]),
            Coding::VarintPlain
            | Coding::VarintDelta
            | Coding::VarintDeltaByKey
            | Coding::VarintRelative => decode_varints(self.data, count),
            Coding::DictVarint => decode_dict_u64_budgeted(self.data, count, budget),
            Coding::Binned2b => decode_binned_2b(self.data, self.bypass, count),
            Coding::NonZeroBitmap => decode_nonzero_u64(self.data, count),
            _ => Err(ObjectError::Layout(format!(
                "unexpected coding {:?} for raw u64 column",
                self.coding
            ))),
        }
    }

    pub fn decode_u32(
        &self,
        count: usize,
        budget: Option<&DecodeBudget>,
    ) -> Result<Vec<u32>, ObjectError> {
        if count > MAX_TOTAL_ROWS {
            return Err(ObjectError::Limit("row count exceeds limit"));
        }
        if let Some(b) = budget {
            b.take(count.saturating_mul(size_of::<u32>()))?;
        }
        match self.coding {
            Coding::Constant => {
                let v = u32::try_from(self.constant_val)
                    .map_err(|_| ObjectError::Layout("column value exceeds u32".into()))?;
                Ok(vec![v; count])
            }
            Coding::VarintPlain | Coding::VarintDeltaByKey | Coding::VarintRelative => {
                if count > self.data.len() {
                    return Err(ObjectError::Truncated);
                }
                let mut out = Vec::with_capacity(count);
                let mut at = 0;
                for _ in 0..count {
                    let v = read_varint(self.data, &mut at)?;
                    out.push(
                        u32::try_from(v)
                            .map_err(|_| ObjectError::Layout("column value exceeds u32".into()))?,
                    );
                }
                if at != self.data.len() {
                    return Err(ObjectError::Layout(
                        "trailing bytes in varint column".into(),
                    ));
                }
                Ok(out)
            }
            Coding::VarintDelta => {
                if count > self.data.len() {
                    return Err(ObjectError::Truncated);
                }
                let mut out = Vec::with_capacity(count);
                let mut at = 0;
                let mut prev = 0_u64;
                for _ in 0..count {
                    let raw = read_varint(self.data, &mut at)?;
                    let v = prev.wrapping_add(zigzag_decode(raw).cast_unsigned());
                    prev = v;
                    out.push(
                        u32::try_from(v)
                            .map_err(|_| ObjectError::Layout("column value exceeds u32".into()))?,
                    );
                }
                if at != self.data.len() {
                    return Err(ObjectError::Layout(
                        "trailing bytes in varint column".into(),
                    ));
                }
                Ok(out)
            }
            _ => {
                let vals = self.decode_u64(count, None)?;
                vals.into_iter()
                    .map(|v| {
                        u32::try_from(v)
                            .map_err(|_| ObjectError::Layout("column value exceeds u32".into()))
                    })
                    .collect()
            }
        }
    }

    pub fn decode_u8(
        &self,
        count: usize,
        budget: Option<&DecodeBudget>,
    ) -> Result<Vec<u8>, ObjectError> {
        if count > MAX_TOTAL_ROWS {
            return Err(ObjectError::Limit("row count exceeds limit"));
        }
        if let Some(b) = budget {
            b.take(count)?;
        }
        match self.coding {
            Coding::Constant => {
                let v = u8::try_from(self.constant_val)
                    .map_err(|_| ObjectError::Layout("column value exceeds u8".into()))?;
                Ok(vec![v; count])
            }
            Coding::VarintPlain | Coding::VarintDeltaByKey | Coding::VarintRelative => {
                if count > self.data.len() {
                    return Err(ObjectError::Truncated);
                }
                let mut out = Vec::with_capacity(count);
                let mut at = 0;
                for _ in 0..count {
                    let v = read_varint(self.data, &mut at)?;
                    out.push(
                        u8::try_from(v)
                            .map_err(|_| ObjectError::Layout("column value exceeds u8".into()))?,
                    );
                }
                if at != self.data.len() {
                    return Err(ObjectError::Layout(
                        "trailing bytes in varint column".into(),
                    ));
                }
                Ok(out)
            }
            Coding::VarintDelta => {
                if count > self.data.len() {
                    return Err(ObjectError::Truncated);
                }
                let mut out = Vec::with_capacity(count);
                let mut at = 0;
                let mut prev = 0_u64;
                for _ in 0..count {
                    let raw = read_varint(self.data, &mut at)?;
                    let v = prev.wrapping_add(zigzag_decode(raw).cast_unsigned());
                    prev = v;
                    out.push(
                        u8::try_from(v)
                            .map_err(|_| ObjectError::Layout("column value exceeds u8".into()))?,
                    );
                }
                if at != self.data.len() {
                    return Err(ObjectError::Layout(
                        "trailing bytes in varint column".into(),
                    ));
                }
                Ok(out)
            }
            _ => {
                let vals = self.decode_u64(count, None)?;
                vals.into_iter()
                    .map(|v| {
                        u8::try_from(v)
                            .map_err(|_| ObjectError::Layout("column value exceeds u8".into()))
                    })
                    .collect()
            }
        }
    }

    /// Creates a zero-allocation streaming cursor over this column's `u64` values.
    ///
    /// When `apply_delta` is true, `Coding::VarintDelta` is delta-decoded on the fly;
    /// when false, raw encoded integers are yielded (used for time columns whose delta
    /// anchor is `SectionReader::base_time`).
    #[expect(
        clippy::too_many_lines,
        reason = "initializes streaming column cursor for every supported Coding variant"
    )]
    pub fn cursor(self, count: usize, apply_delta: bool) -> Result<ColumnCursor<'a>, ObjectError> {
        if count > MAX_TOTAL_ROWS {
            return Err(ObjectError::Limit("row count exceeds limit"));
        }
        match self.coding {
            Coding::Constant => Ok(ColumnCursor::Constant {
                value: self.constant_val,
                remaining: count,
            }),
            Coding::VarintPlain | Coding::VarintDeltaByKey | Coding::VarintRelative => {
                if count > self.data.len() {
                    return Err(ObjectError::Truncated);
                }
                Ok(ColumnCursor::VarintPlain {
                    data: self.data,
                    at: 0,
                    remaining: count,
                })
            }
            Coding::VarintDelta => {
                if count > self.data.len() {
                    return Err(ObjectError::Truncated);
                }
                if apply_delta {
                    Ok(ColumnCursor::VarintDelta {
                        data: self.data,
                        at: 0,
                        prev: 0,
                        remaining: count,
                    })
                } else {
                    Ok(ColumnCursor::VarintPlain {
                        data: self.data,
                        at: 0,
                        remaining: count,
                    })
                }
            }
            Coding::DictVarint => {
                let mut at = 0_usize;
                let dict_len = usize::try_from(read_varint(self.data, &mut at)?)
                    .map_err(|_| ObjectError::Limit("dictionary size overflow"))?;
                if dict_len > MAX_TOTAL_ROWS {
                    return Err(ObjectError::Limit("dictionary exceeds limit"));
                }
                if dict_len > self.data.len().saturating_sub(at) {
                    return Err(ObjectError::Truncated);
                }
                let mut dict = Vec::with_capacity(dict_len);
                for _ in 0..dict_len {
                    dict.push(read_varint(self.data, &mut at)?);
                }
                if count > self.data.len().saturating_sub(at) {
                    return Err(ObjectError::Truncated);
                }
                Ok(ColumnCursor::DictVarint {
                    dict,
                    data: self.data,
                    at,
                    remaining: count,
                })
            }
            Coding::Binned2b => {
                if self.data.len() != count {
                    return Err(ObjectError::Layout(
                        "binned-2b class stream length disagrees with row count".into(),
                    ));
                }
                Ok(ColumnCursor::Binned2b {
                    classes: self.data,
                    mantissa: self.bypass,
                    idx: 0,
                    at: 0,
                    acc: 0,
                    bits: 0,
                })
            }
            Coding::NonZeroBitmap => {
                let bitmap_len = count.div_ceil(8);
                if self.data.len() < bitmap_len {
                    return Err(ObjectError::Truncated);
                }
                let bitmap = &self.data[..bitmap_len];
                let rem = count & 7;
                if rem != 0
                    && let Some(&last) = bitmap.last()
                    && (last >> rem) != 0
                {
                    return Err(ObjectError::Layout(
                        "non-zero padding bits in nonzero bitmap".into(),
                    ));
                }
                let set_bits: usize = bitmap.iter().map(|b| b.count_ones() as usize).sum();
                if set_bits > self.data.len().saturating_sub(bitmap_len) {
                    return Err(ObjectError::Truncated);
                }
                Ok(ColumnCursor::NonZeroBitmap {
                    bitmap,
                    data: self.data,
                    at: bitmap_len,
                    idx: 0,
                    count,
                })
            }
            _ => Err(ObjectError::Layout(format!(
                "unexpected coding {:?} for streaming u64 column",
                self.coding
            ))),
        }
    }
}

pub enum ColumnCursor<'a> {
    Constant {
        value: u64,
        remaining: usize,
    },
    VarintPlain {
        data: &'a [u8],
        at: usize,
        remaining: usize,
    },
    VarintDelta {
        data: &'a [u8],
        at: usize,
        prev: u64,
        remaining: usize,
    },
    DictVarint {
        dict: Vec<u64>,
        data: &'a [u8],
        at: usize,
        remaining: usize,
    },
    Binned2b {
        classes: &'a [u8],
        mantissa: &'a [u8],
        idx: usize,
        at: usize,
        acc: u128,
        bits: u32,
    },
    NonZeroBitmap {
        bitmap: &'a [u8],
        data: &'a [u8],
        at: usize,
        idx: usize,
        count: usize,
    },
}

impl ColumnCursor<'_> {
    #[inline]
    #[expect(
        clippy::cast_possible_truncation,
        clippy::too_many_lines,
        reason = "binned-2b masked low bits fit in u64 and inline dispatch avoids per-element virtual calls"
    )]
    pub fn next_u64(&mut self) -> Result<u64, ObjectError> {
        match self {
            Self::Constant { value, remaining } => {
                *remaining = remaining.saturating_sub(1);
                Ok(*value)
            }
            Self::VarintPlain {
                data,
                at,
                remaining,
            } => {
                *remaining = remaining.saturating_sub(1);
                read_varint(data, at)
            }
            Self::VarintDelta {
                data,
                at,
                prev,
                remaining,
            } => {
                *remaining = remaining.saturating_sub(1);
                let raw = read_varint(data, at)?;
                let value = (*prev).wrapping_add(zigzag_decode(raw).cast_unsigned());
                *prev = value;
                Ok(value)
            }
            Self::DictVarint {
                dict,
                data,
                at,
                remaining,
            } => {
                *remaining = remaining.saturating_sub(1);
                let idx = usize::try_from(read_varint(data, at)?)
                    .map_err(|_| ObjectError::Layout("dictionary index overflow".into()))?;
                dict.get(idx)
                    .copied()
                    .ok_or_else(|| ObjectError::Layout("dictionary index out of bounds".into()))
            }
            Self::Binned2b {
                classes,
                mantissa,
                idx,
                at,
                acc,
                bits,
            } => {
                let cls = *classes.get(*idx).ok_or(ObjectError::Truncated)?;
                *idx += 1;
                if cls < 4 {
                    return Ok(u64::from(cls));
                }
                let width = u32::from(cls >> 2) + 2;
                if !(3..=64).contains(&width) {
                    return Err(ObjectError::Layout(format!(
                        "invalid binned-2b bit width {width}"
                    )));
                }
                let top2 = u64::from(cls & 0x3);
                let rem = width - 3;
                let low = if rem == 0 {
                    0_u64
                } else {
                    if *bits < rem {
                        if let Some(chunk) = mantissa.get(*at..*at + 8)
                            && *bits <= 64
                        {
                            let word = u64::from_le_bytes([
                                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5],
                                chunk[6], chunk[7],
                            ]);
                            *acc |= u128::from(word) << *bits;
                            *bits += 64;
                            *at += 8;
                        } else {
                            while *bits < rem {
                                let byte = *mantissa.get(*at).ok_or(ObjectError::Truncated)?;
                                *at += 1;
                                *acc |= u128::from(byte) << *bits;
                                *bits += 8;
                            }
                        }
                    }
                    let mask = (1_u64 << rem) - 1;
                    let val = (*acc as u64) & mask;
                    *acc >>= rem;
                    *bits -= rem;
                    val
                };
                Ok(((4_u64 | top2) << rem) | low)
            }
            Self::NonZeroBitmap {
                bitmap,
                data,
                at,
                idx,
                count,
            } => {
                let i = *idx;
                if i >= *count {
                    return Err(ObjectError::Truncated);
                }
                *idx = i + 1;
                let byte = bitmap.get(i >> 3).copied().unwrap_or(0);
                if (byte >> (i & 7)) & 1 != 0 {
                    read_varint(data, at)
                } else {
                    Ok(0)
                }
            }
        }
    }

    #[inline]
    pub fn next_u32(&mut self) -> Result<u32, ObjectError> {
        let v = self.next_u64()?;
        u32::try_from(v).map_err(|_| ObjectError::Layout("column value exceeds u32".into()))
    }

    #[inline]
    pub fn next_u8(&mut self) -> Result<u8, ObjectError> {
        let v = self.next_u64()?;
        u8::try_from(v).map_err(|_| ObjectError::Layout("column value exceeds u8".into()))
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::too_many_lines,
        reason = "binned-2b masked low bits fit in u64 and batched dispatch hoists codec matching out of row loops"
    )]
    pub fn fill_u64(&mut self, out: &mut [u64]) -> Result<(), ObjectError> {
        let n = out.len();
        if n == 0 {
            return Ok(());
        }
        match self {
            Self::Constant { value, remaining } => {
                if n > *remaining {
                    return Err(ObjectError::Truncated);
                }
                out.fill(*value);
                *remaining -= n;
                Ok(())
            }
            Self::VarintPlain {
                data,
                at,
                remaining,
            } => {
                if n > *remaining {
                    return Err(ObjectError::Truncated);
                }
                let mut pos = *at;
                for slot in out.iter_mut() {
                    *slot = read_varint(data, &mut pos)?;
                }
                *at = pos;
                *remaining -= n;
                Ok(())
            }
            Self::VarintDelta {
                data,
                at,
                prev,
                remaining,
            } => {
                if n > *remaining {
                    return Err(ObjectError::Truncated);
                }
                let mut pos = *at;
                let mut p = *prev;
                for slot in out.iter_mut() {
                    let raw = read_varint(data, &mut pos)?;
                    p = p.wrapping_add(zigzag_decode(raw).cast_unsigned());
                    *slot = p;
                }
                *at = pos;
                *prev = p;
                *remaining -= n;
                Ok(())
            }
            Self::DictVarint {
                dict,
                data,
                at,
                remaining,
            } => {
                if n > *remaining {
                    return Err(ObjectError::Truncated);
                }
                let mut pos = *at;
                let table = dict.as_slice();
                for slot in out.iter_mut() {
                    let idx = usize::try_from(read_varint(data, &mut pos)?)
                        .map_err(|_| ObjectError::Layout("dictionary index overflow".into()))?;
                    *slot = *table.get(idx).ok_or_else(|| {
                        ObjectError::Layout("dictionary index out of bounds".into())
                    })?;
                }
                *at = pos;
                *remaining -= n;
                Ok(())
            }
            Self::Binned2b {
                classes,
                mantissa,
                idx,
                at,
                acc,
                bits,
            } => {
                let Some(cls_slice) = classes.get(*idx..*idx + n) else {
                    return Err(ObjectError::Truncated);
                };
                let mut pos = *at;
                let mut a = *acc;
                let mut b = *bits;
                for (slot, &cls) in out.iter_mut().zip(cls_slice) {
                    if cls < 4 {
                        *slot = u64::from(cls);
                        continue;
                    }
                    let width = u32::from(cls >> 2) + 2;
                    if !(3..=64).contains(&width) {
                        return Err(ObjectError::Layout(format!(
                            "invalid binned-2b bit width {width}"
                        )));
                    }
                    let top2 = u64::from(cls & 0x3);
                    let rem = width - 3;
                    let low = if rem == 0 {
                        0_u64
                    } else {
                        if b < rem {
                            if let Some(chunk) = mantissa.get(pos..pos + 8)
                                && b <= 64
                            {
                                let word = u64::from_le_bytes([
                                    chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5],
                                    chunk[6], chunk[7],
                                ]);
                                a |= u128::from(word) << b;
                                b += 64;
                                pos += 8;
                            } else {
                                while b < rem {
                                    let byte = *mantissa.get(pos).ok_or(ObjectError::Truncated)?;
                                    pos += 1;
                                    a |= u128::from(byte) << b;
                                    b += 8;
                                }
                            }
                        }
                        let mask = (1_u64 << rem) - 1;
                        let val = (a as u64) & mask;
                        a >>= rem;
                        b -= rem;
                        val
                    };
                    *slot = ((4_u64 | top2) << rem) | low;
                }
                *idx += n;
                *at = pos;
                *acc = a;
                *bits = b;
                Ok(())
            }
            Self::NonZeroBitmap {
                bitmap,
                data,
                at,
                idx,
                count,
            } => {
                if *idx + n > *count {
                    return Err(ObjectError::Truncated);
                }
                let mut pos = *at;
                let base = *idx;
                for (j, slot) in out.iter_mut().enumerate() {
                    let i = base + j;
                    let byte = bitmap.get(i >> 3).copied().unwrap_or(0);
                    *slot = if (byte >> (i & 7)) & 1 != 0 {
                        read_varint(data, &mut pos)?
                    } else {
                        0
                    };
                }
                *idx = base + n;
                *at = pos;
                Ok(())
            }
        }
    }

    pub fn fill_u32(&mut self, out: &mut [u32]) -> Result<(), ObjectError> {
        let n = out.len();
        if n == 0 {
            return Ok(());
        }
        match self {
            Self::Constant { value, remaining } => {
                if n > *remaining {
                    return Err(ObjectError::Truncated);
                }
                let v = u32::try_from(*value)
                    .map_err(|_| ObjectError::Layout("column value exceeds u32".into()))?;
                out.fill(v);
                *remaining -= n;
                Ok(())
            }
            Self::VarintPlain {
                data,
                at,
                remaining,
            } => {
                if n > *remaining {
                    return Err(ObjectError::Truncated);
                }
                let mut pos = *at;
                for slot in out.iter_mut() {
                    let v = read_varint(data, &mut pos)?;
                    *slot = u32::try_from(v)
                        .map_err(|_| ObjectError::Layout("column value exceeds u32".into()))?;
                }
                *at = pos;
                *remaining -= n;
                Ok(())
            }
            Self::VarintDelta {
                data,
                at,
                prev,
                remaining,
            } => {
                if n > *remaining {
                    return Err(ObjectError::Truncated);
                }
                let mut pos = *at;
                let mut p = *prev;
                for slot in out.iter_mut() {
                    let raw = read_varint(data, &mut pos)?;
                    p = p.wrapping_add(zigzag_decode(raw).cast_unsigned());
                    *slot = u32::try_from(p)
                        .map_err(|_| ObjectError::Layout("column value exceeds u32".into()))?;
                }
                *at = pos;
                *prev = p;
                *remaining -= n;
                Ok(())
            }
            _ => {
                for slot in out.iter_mut() {
                    *slot = self.next_u32()?;
                }
                Ok(())
            }
        }
    }

    pub fn fill_u8(&mut self, out: &mut [u8]) -> Result<(), ObjectError> {
        let n = out.len();
        if n == 0 {
            return Ok(());
        }
        if let Self::Constant { value, remaining } = self {
            if n > *remaining {
                return Err(ObjectError::Truncated);
            }
            let v = u8::try_from(*value)
                .map_err(|_| ObjectError::Layout("column value exceeds u8".into()))?;
            out.fill(v);
            *remaining -= n;
            return Ok(());
        }
        for slot in out.iter_mut() {
            *slot = self.next_u8()?;
        }
        Ok(())
    }

    pub fn finish(self) -> Result<(), ObjectError> {
        match self {
            Self::Constant { remaining, .. } => {
                if remaining != 0 {
                    return Err(ObjectError::Layout("unconsumed constant column".into()));
                }
                Ok(())
            }
            Self::VarintPlain {
                data,
                at,
                remaining,
            }
            | Self::VarintDelta {
                data,
                at,
                remaining,
                ..
            } => {
                if remaining != 0 || at != data.len() {
                    return Err(ObjectError::Layout(
                        "trailing bytes in varint column".into(),
                    ));
                }
                Ok(())
            }
            Self::DictVarint {
                data,
                at,
                remaining,
                ..
            } => {
                if remaining != 0 || at != data.len() {
                    return Err(ObjectError::Layout(
                        "trailing bytes in dictionary column".into(),
                    ));
                }
                Ok(())
            }
            Self::Binned2b {
                classes,
                mantissa,
                idx,
                mut at,
                mut acc,
                mut bits,
            } => {
                if idx != classes.len() {
                    return Err(ObjectError::Layout(
                        "unconsumed binned-2b class entries".into(),
                    ));
                }
                let extra_bytes = (bits / 8) as usize;
                if extra_bytes > 0 {
                    let kept_bits = bits - (bits / 8) * 8;
                    if (acc >> kept_bits) != 0 {
                        return Err(ObjectError::Layout(
                            "trailing bytes or non-zero padding in binned-2b mantissa".into(),
                        ));
                    }
                    let rem_mask = if kept_bits == 0 {
                        0
                    } else {
                        (1_u128 << kept_bits) - 1
                    };
                    acc &= rem_mask;
                    bits = kept_bits;
                    at = at.saturating_sub(extra_bytes);
                }
                if at != mantissa.len() || (bits > 0 && acc != 0) {
                    return Err(ObjectError::Layout(
                        "trailing bytes or non-zero padding in binned-2b mantissa".into(),
                    ));
                }
                Ok(())
            }
            Self::NonZeroBitmap {
                data,
                at,
                idx,
                count,
                ..
            } => {
                if idx != count || at != data.len() {
                    return Err(ObjectError::Layout(
                        "trailing bytes in nonzero bitmap column".into(),
                    ));
                }
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ColumnSlot {
    frame_idx: usize,
    coding: Coding,
    key_col: u8,
    constant_val: u64,
    data_range: Range<usize>,
    bypass_range: Range<usize>,
}

#[derive(Debug)]
enum ColumnMap {
    Small(Vec<(u16, u8, ColumnSlot)>),
    Large(HashMap<(u16, u8), ColumnSlot>),
}

impl ColumnMap {
    const SMALL_LIMIT: usize = 32;

    const fn new() -> Self {
        Self::Small(Vec::new())
    }

    fn len(&self) -> usize {
        match self {
            Self::Small(v) => v.len(),
            Self::Large(m) => m.len(),
        }
    }

    fn reserve(&mut self, additional: usize) {
        match self {
            Self::Small(v) => {
                if v.len().saturating_add(additional) > Self::SMALL_LIMIT {
                    let mut map = HashMap::with_capacity_and_hasher(
                        v.len().saturating_add(additional),
                        foldhash::fast::RandomState::default(),
                    );
                    for (g, c, s) in v.drain(..) {
                        map.insert((g, c), s);
                    }
                    *self = Self::Large(map);
                } else {
                    v.reserve(additional);
                }
            }
            Self::Large(m) => m.reserve(additional),
        }
    }

    fn get(&self, group: u16, col_id: u8) -> Option<&ColumnSlot> {
        match self {
            Self::Small(v) => v
                .iter()
                .find(|(g, c, _)| *g == group && *c == col_id)
                .map(|(_, _, s)| s),
            Self::Large(m) => m.get(&(group, col_id)),
        }
    }

    fn insert(&mut self, group: u16, col_id: u8, slot: ColumnSlot) -> bool {
        match self {
            Self::Small(v) => {
                if v.iter().any(|(g, c, _)| *g == group && *c == col_id) {
                    return true;
                }
                if v.len() >= Self::SMALL_LIMIT {
                    let mut map = HashMap::with_capacity_and_hasher(
                        v.len() + 1,
                        foldhash::fast::RandomState::default(),
                    );
                    for (g, c, s) in v.drain(..) {
                        map.insert((g, c), s);
                    }
                    let dup = map.insert((group, col_id), slot).is_some();
                    *self = Self::Large(map);
                    dup
                } else {
                    v.push((group, col_id, slot));
                    false
                }
            }
            Self::Large(m) => m.insert((group, col_id), slot).is_some(),
        }
    }
}

#[derive(Debug)]
pub struct PageReader<'a> {
    pub rows: u32,
    pub groups: Vec<GroupEntry>,
    raw_frames: Vec<Cow<'a, [u8]>>,
    bypass_frames: Vec<&'a [u8]>,
    columns: ColumnMap,
    budget: Option<&'a DecodeBudget>,
    charged_bytes: usize,
}

impl Drop for PageReader<'_> {
    fn drop(&mut self) {
        if self.charged_bytes > 0
            && let Some(budget) = self.budget
        {
            budget.release(self.charged_bytes);
        }
    }
}

impl<'a> PageReader<'a> {
    fn materialize(&self, slot: &ColumnSlot) -> DecodedColumn<'_> {
        DecodedColumn {
            coding: slot.coding,
            key_col: slot.key_col,
            constant_val: slot.constant_val,
            data: &self.raw_frames[slot.frame_idx][slot.data_range.clone()],
            bypass: &self.bypass_frames[slot.frame_idx][slot.bypass_range.clone()],
        }
    }

    pub fn column(&self, group: u16, col_id: u8) -> Result<DecodedColumn<'_>, ObjectError> {
        self.columns
            .get(group, col_id)
            .map(|slot| self.materialize(slot))
            .ok_or_else(|| {
                ObjectError::Layout(format!("missing column ({group}, {col_id}) in page"))
            })
    }

    #[must_use]
    pub fn optional_column(&self, group: u16, col_id: u8) -> Option<DecodedColumn<'_>> {
        self.columns
            .get(group, col_id)
            .map(|slot| self.materialize(slot))
    }

    pub fn charge(&self, bytes: usize) -> Result<(), ObjectError> {
        if let Some(budget) = self.budget {
            budget.take(bytes)?;
        }
        Ok(())
    }

    #[must_use]
    pub const fn budget(&self) -> Option<&'a DecodeBudget> {
        self.budget
    }
}

#[derive(Debug)]
enum SectionPages<'a> {
    Single([PageEntry; 1], &'a [u8]),
    Many(Vec<PageEntry>, Vec<&'a [u8]>),
}

impl<'a> SectionPages<'a> {
    const fn len(&self) -> usize {
        match self {
            Self::Single(_, _) => 1,
            Self::Many(entries, _) => entries.len(),
        }
    }

    fn entries(&self) -> &[PageEntry] {
        match self {
            Self::Single(entry, _) => entry,
            Self::Many(entries, _) => entries,
        }
    }

    fn get_slice(&self, index: usize) -> Option<&'a [u8]> {
        match self {
            Self::Single(_, slice) => (index == 0).then_some(*slice),
            Self::Many(_, slices) => slices.get(index).copied(),
        }
    }
}

#[derive(Debug)]
pub struct SectionReader<'a, 'b> {
    pub kind: SectionKind,
    pub version: u8,
    pub time_unit: TimeUnit,
    pub rows: u32,
    pub uncompressed_len: u32,
    pub base_time: i64,
    pages: SectionPages<'a>,
    budget: Option<&'b DecodeBudget>,
}

impl<'a> SectionReader<'a, 'static> {
    pub fn open(bytes: &'a [u8], expected_kind: SectionKind) -> Result<Self, ObjectError> {
        Self::open_inner(bytes, expected_kind, None)
    }
}

impl<'a, 'b> SectionReader<'a, 'b> {
    pub fn open_budgeted(
        bytes: &'a [u8],
        expected_kind: SectionKind,
        budget: &'b DecodeBudget,
    ) -> Result<Self, ObjectError> {
        Self::open_inner(bytes, expected_kind, Some(budget))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "validates section header and optional page directory in one pass"
    )]
    fn open_inner(
        bytes: &'a [u8],
        expected_kind: SectionKind,
        budget: Option<&'b DecodeBudget>,
    ) -> Result<Self, ObjectError> {
        let header = SectionHeader::read_from_bytes(
            bytes
                .get(..SECTION_HEADER_LEN)
                .ok_or(ObjectError::Truncated)?,
        )
        .map_err(|_| ObjectError::Truncated)?;

        let kind = SectionKind::from_number(header.kind.get()).ok_or_else(|| {
            ObjectError::UnknownValue {
                what: "section kind",
                value: u64::from(header.kind.get()),
            }
        })?;
        if kind != expected_kind {
            return Err(ObjectError::Layout(format!(
                "expected section {expected_kind:?}, got {kind:?}"
            )));
        }

        if header.reserved != 0 || (header.flags & !SECTION_FLAG_PAGED) != 0 {
            return Err(ObjectError::NonZeroReserved("section header"));
        }

        let time_unit =
            TimeUnit::from_number(header.time_unit).ok_or_else(|| ObjectError::UnknownValue {
                what: "time unit",
                value: u64::from(header.time_unit),
            })?;
        let page_count = header.page_count.get() as usize;
        if page_count == 0 || page_count > MAX_PAGES {
            return Err(ObjectError::Limit("invalid page count in section"));
        }

        let rows = header.rows.get();
        if (rows as usize) > MAX_TOTAL_ROWS {
            return Err(ObjectError::Limit("section row count exceeds limit"));
        }

        let is_paged = header.flags & SECTION_FLAG_PAGED != 0;
        if !is_paged {
            if page_count != 1 {
                return Err(ObjectError::Layout(
                    "unpaged section must have page_count == 1".into(),
                ));
            }
            if (header.uncompressed_len.get() as usize) > MAX_PAGE_RAW_BYTES {
                return Err(ObjectError::Limit(
                    "section uncompressed_len exceeds maximum page size",
                ));
            }
            let payload = bytes
                .get(SECTION_HEADER_LEN..)
                .ok_or(ObjectError::Truncated)?;
            let stored_len =
                u32::try_from(payload.len()).map_err(|_| ObjectError::Limit("page exceeds u32"))?;
            let entry = PageEntry {
                min_key: i64::MIN.into(),
                max_key: i64::MAX.into(),
                stored_len: stored_len.into(),
                uncompressed_len: header.uncompressed_len,
                rows: header.rows,
            };
            return Ok(Self {
                kind,
                version: header.version,
                time_unit,
                rows,
                uncompressed_len: header.uncompressed_len.get(),
                base_time: header.base_time.get(),
                pages: SectionPages::Single([entry], payload),
                budget,
            });
        }

        let dir_len = page_count
            .checked_mul(PAGE_ENTRY_LEN)
            .ok_or(ObjectError::Limit("page directory overflow"))?;
        let dir_end = SECTION_HEADER_LEN
            .checked_add(dir_len)
            .ok_or(ObjectError::Limit("page directory overflow"))?;
        let dir_bytes = bytes
            .get(SECTION_HEADER_LEN..dir_end)
            .ok_or(ObjectError::Truncated)?;
        let entries =
            <[PageEntry]>::ref_from_bytes(dir_bytes).map_err(|_| ObjectError::Truncated)?;

        let mut at = dir_end;
        let mut page_slices = Vec::with_capacity(page_count);
        let mut sum_rows = 0_u32;
        for entry in entries {
            if entry.min_key.get() > entry.max_key.get() {
                return Err(ObjectError::Layout(
                    "page entry min_key exceeds max_key".into(),
                ));
            }
            if (entry.uncompressed_len.get() as usize) > MAX_PAGE_RAW_BYTES {
                return Err(ObjectError::Limit(
                    "page uncompressed_len exceeds maximum page size",
                ));
            }
            let plen = entry.stored_len.get() as usize;
            let next = at
                .checked_add(plen)
                .ok_or(ObjectError::Limit("page slice overflow"))?;
            let slice = bytes.get(at..next).ok_or(ObjectError::Truncated)?;
            page_slices.push(slice);
            at = next;
            sum_rows = sum_rows
                .checked_add(entry.rows.get())
                .ok_or(ObjectError::Limit("section row count overflow"))?;
        }
        if at != bytes.len() {
            return Err(ObjectError::Layout(
                "trailing bytes after paged section payloads".into(),
            ));
        }
        if sum_rows != rows {
            return Err(ObjectError::Layout(
                "sum of page row counts disagrees with section header".into(),
            ));
        }

        Ok(Self {
            kind,
            version: header.version,
            time_unit,
            rows,
            uncompressed_len: header.uncompressed_len.get(),
            base_time: header.base_time.get(),
            pages: SectionPages::Many(entries.to_vec(), page_slices),
            budget,
        })
    }

    #[must_use]
    pub fn page_entry(&self, index: usize) -> Option<&PageEntry> {
        self.pages.entries().get(index)
    }

    #[must_use]
    pub const fn page_count(&self) -> usize {
        self.pages.len()
    }

    #[must_use]
    pub fn pages(&self) -> &[PageEntry] {
        self.pages.entries()
    }

    #[must_use]
    pub fn pages_overlapping(&self, query_min: i64, query_max: i64) -> Vec<usize> {
        self.pages
            .entries()
            .iter()
            .enumerate()
            .filter_map(|(idx, p)| {
                (p.max_key.get() >= query_min && p.min_key.get() <= query_max).then_some(idx)
            })
            .collect()
    }

    pub fn read_page(&self, page_index: usize) -> Result<PageReader<'_>, ObjectError> {
        self.read_page_frames(page_index, usize::MAX)
    }

    pub fn read_single_page(&self) -> Result<PageReader<'_>, ObjectError> {
        if self.pages.len() != 1 {
            return Err(ObjectError::Layout(format!(
                "section {:?} expected 1 page, found {}",
                self.kind,
                self.pages.len()
            )));
        }
        let page = self.read_page(0)?;
        if page.rows != self.rows {
            return Err(ObjectError::Layout(format!(
                "section {:?} page row count disagrees with section header",
                self.kind
            )));
        }
        Ok(page)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "validates page frame headers, enforces decode budget, and decompresses requested frames"
    )]
    pub fn read_page_frames(
        &self,
        page_index: usize,
        max_frames: usize,
    ) -> Result<PageReader<'_>, ObjectError> {
        let entry = self
            .pages
            .entries()
            .get(page_index)
            .ok_or_else(|| ObjectError::Layout(format!("page {page_index} out of bounds")))?;
        let slice = self
            .pages
            .get_slice(page_index)
            .ok_or_else(|| ObjectError::Layout(format!("page {page_index} out of bounds")))?;

        let local_budget = DecodeBudget::new(MAX_PAGE_RAW_BYTES);
        let budget = self.budget.unwrap_or(&local_budget);

        let mut at = 0_usize;
        let frame_count = usize::from(*slice.get(at).ok_or(ObjectError::Truncated)?);
        at += 1;
        if frame_count == 0 || frame_count > 16 {
            return Err(ObjectError::Limit("invalid frame count in page"));
        }

        let mut groups: Vec<GroupEntry> = Vec::new();
        let frames_to_decode = frame_count.min(max_frames);
        let mut raw_frames: Vec<Cow<'_, [u8]>> = Vec::with_capacity(frames_to_decode);
        let mut bypass_frames: Vec<&[u8]> = Vec::with_capacity(frames_to_decode);
        let mut columns = ColumnMap::new();
        let mut total_uncomp = 0_usize;
        let mut charged_bytes = 0_usize;

        for frame_idx in 0..frame_count {
            let codec_raw = *slice.get(at).ok_or(ObjectError::Truncated)?;
            at += 1;
            let codec = Codec::from_number(codec_raw).ok_or_else(|| ObjectError::UnknownValue {
                what: "frame codec",
                value: u64::from(codec_raw),
            })?;
            let stored_len = usize::try_from(read_varint(slice, &mut at)?)
                .map_err(|_| ObjectError::Limit("frame stored_len overflow"))?;
            let uncomp_len = usize::try_from(read_varint(slice, &mut at)?)
                .map_err(|_| ObjectError::Limit("frame uncompressed_len overflow"))?;
            let bypass_len = usize::try_from(read_varint(slice, &mut at)?)
                .map_err(|_| ObjectError::Limit("frame bypass_len overflow"))?;
            total_uncomp = total_uncomp
                .checked_add(uncomp_len)
                .and_then(|n| n.checked_add(bypass_len))
                .ok_or(ObjectError::Limit("page uncompressed size overflow"))?;

            let stored_end = at
                .checked_add(stored_len)
                .ok_or(ObjectError::Limit("frame end overflow"))?;
            let bypass_end = stored_end
                .checked_add(bypass_len)
                .ok_or(ObjectError::Limit("frame bypass end overflow"))?;
            let stored_bytes = slice.get(at..stored_end).ok_or(ObjectError::Truncated)?;
            let bypass_bytes = slice
                .get(stored_end..bypass_end)
                .ok_or(ObjectError::Truncated)?;
            at = bypass_end;

            if frame_idx >= frames_to_decode {
                continue;
            }

            if bypass_len > MAX_PAGE_RAW_BYTES {
                if charged_bytes > 0 {
                    budget.release(charged_bytes);
                }
                return Err(ObjectError::Limit("bypass stream exceeds maximum size"));
            }
            let (raw, frame_charged) =
                match decompress_cow_budgeted(codec, stored_bytes, uncomp_len, budget) {
                    Ok(v) => v,
                    Err(e) => {
                        if charged_bytes > 0 {
                            budget.release(charged_bytes);
                        }
                        return Err(e);
                    }
                };
            charged_bytes = charged_bytes.saturating_add(frame_charged);
            if let Err(e) =
                decode_frame_into(frame_idx, &raw, bypass_bytes, &mut groups, &mut columns)
            {
                if charged_bytes > 0 {
                    budget.release(charged_bytes);
                }
                return Err(e);
            }
            raw_frames.push(raw);
            bypass_frames.push(bypass_bytes);
        }

        if at != slice.len() {
            if charged_bytes > 0 {
                budget.release(charged_bytes);
            }
            return Err(ObjectError::Layout(
                "trailing bytes after page frames".into(),
            ));
        }
        if total_uncomp != entry.uncompressed_len.get() as usize {
            if charged_bytes > 0 {
                budget.release(charged_bytes);
            }
            return Err(ObjectError::Layout(
                "page uncompressed_len disagrees with frame headers".into(),
            ));
        }

        Ok(PageReader {
            rows: entry.rows.get(),
            groups,
            raw_frames,
            bypass_frames,
            columns,
            budget: self.budget,
            charged_bytes: if self.budget.is_some() {
                charged_bytes
            } else {
                0
            },
        })
    }

    pub fn charge(&self, bytes: usize) -> Result<(), ObjectError> {
        if let Some(budget) = self.budget {
            budget.take(bytes)?;
        }
        Ok(())
    }

    #[must_use]
    pub const fn budget(&self) -> Option<&'b DecodeBudget> {
        self.budget
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "parses page frame header, group table, and column descriptors"
)]
fn decode_frame_into(
    frame_idx: usize,
    raw: &[u8],
    bypass: &[u8],
    groups: &mut Vec<GroupEntry>,
    columns: &mut ColumnMap,
) -> Result<(), ObjectError> {
    let mut at = 0_usize;
    let group_count = usize::try_from(read_varint(raw, &mut at)?)
        .map_err(|_| ObjectError::Limit("group count overflow"))?;
    if groups.len().saturating_add(group_count) > MAX_GROUPS {
        return Err(ObjectError::Limit("too many groups"));
    }
    let groups_bytes_len = group_count
        .checked_mul(GROUP_ENTRY_LEN)
        .ok_or(ObjectError::Limit("group bytes overflow"))?;
    let groups_end = at
        .checked_add(groups_bytes_len)
        .ok_or(ObjectError::Limit("group end overflow"))?;
    let group_entries =
        <[GroupEntry]>::ref_from_bytes(raw.get(at..groups_end).ok_or(ObjectError::Truncated)?)
            .map_err(|_| ObjectError::Truncated)?;
    let group_base = groups.len();
    groups.extend_from_slice(group_entries);
    at = groups_end;

    let col_count = usize::try_from(read_varint(raw, &mut at)?)
        .map_err(|_| ObjectError::Limit("column count overflow"))?;
    if columns.len().saturating_add(col_count) > MAX_COLUMNS {
        return Err(ObjectError::Limit("too many columns"));
    }
    columns.reserve(col_count);

    let mut specs = Vec::with_capacity(col_count);
    for _ in 0..col_count {
        let enc_group = read_varint(raw, &mut at)?;
        let group = if enc_group == 0 {
            WHOLE_SECTION_GROUP
        } else {
            let local = usize::try_from(enc_group - 1)
                .map_err(|_| ObjectError::Layout("group index overflow".into()))?;
            let resolved = if group_count > 0 {
                if local >= group_count {
                    return Err(ObjectError::Layout("column group out of bounds".into()));
                }
                group_base + local
            } else {
                if local >= groups.len() {
                    return Err(ObjectError::Layout("column group out of bounds".into()));
                }
                local
            };
            u16::try_from(resolved).map_err(|_| ObjectError::Limit("group index exceeds u16"))?
        };
        let col_id = *raw.get(at).ok_or(ObjectError::Truncated)?;
        let coding_raw = *raw.get(at + 1).ok_or(ObjectError::Truncated)?;
        let key_col = *raw.get(at + 2).ok_or(ObjectError::Truncated)?;
        at += 3;
        let coding = Coding::from_number(coding_raw).ok_or_else(|| ObjectError::UnknownValue {
            what: "column coding",
            value: u64::from(coding_raw),
        })?;
        let (constant_val, data_len, bypass_len) = if coding == Coding::Constant {
            (read_varint(raw, &mut at)?, 0_usize, 0_usize)
        } else {
            let dlen = usize::try_from(read_varint(raw, &mut at)?)
                .map_err(|_| ObjectError::Limit("column payload len overflow"))?;
            let blen = if coding == Coding::Binned2b {
                usize::try_from(read_varint(raw, &mut at)?)
                    .map_err(|_| ObjectError::Limit("column bypass len overflow"))?
            } else {
                0_usize
            };
            (0_u64, dlen, blen)
        };
        specs.push((
            group,
            col_id,
            coding,
            key_col,
            constant_val,
            data_len,
            bypass_len,
        ));
    }

    let mut b_at = 0_usize;
    for (group, col_id, coding, key_col, constant_val, data_len, bypass_len) in specs {
        let d_end = at
            .checked_add(data_len)
            .ok_or(ObjectError::Limit("column payload end overflow"))?;
        if d_end > raw.len() {
            return Err(ObjectError::Truncated);
        }
        let data_range = at..d_end;
        at = d_end;

        let b_end = b_at
            .checked_add(bypass_len)
            .ok_or(ObjectError::Limit("column bypass end overflow"))?;
        if b_end > bypass.len() {
            return Err(ObjectError::Truncated);
        }
        let bypass_range = b_at..b_end;
        b_at = b_end;

        if columns.insert(
            group,
            col_id,
            ColumnSlot {
                frame_idx,
                coding,
                key_col,
                constant_val,
                data_range,
                bypass_range,
            },
        ) {
            return Err(ObjectError::Layout(format!(
                "duplicate column ({group}, {col_id})"
            )));
        }
    }

    if at != raw.len() || b_at != bypass.len() {
        return Err(ObjectError::Layout(
            "trailing bytes in decoded page frame".into(),
        ));
    }

    Ok(())
}
