use std::borrow::Cow;
use std::ops::Range;

use foldhash::HashMap;
use zerocopy::FromBytes as _;

use super::encodings::read_varint;
use super::{
    Codec, Coding, DecodeBudget, DecodedColumn, GroupEntry, PageEntry, SECTION_FLAG_PAGED,
    SectionHeader, WHOLE_SECTION_GROUP, decompress_cow_budgeted,
};
use crate::object::{
    GROUP_ENTRY_LEN, MAX_COLUMNS, MAX_GROUPS, MAX_PAGE_RAW_BYTES, MAX_PAGES, MAX_TOTAL_ROWS,
    ObjectError, PAGE_ENTRY_LEN, SECTION_HEADER_LEN, SectionKind, TimeUnit,
};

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
