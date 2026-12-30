use zerocopy::IntoBytes as _;

use super::encodings::{
    encode_binned_2b, encode_varints_delta_iter, encode_varints_iter, pick_best_u64_coding,
    write_varint,
};
use super::zstd;
use super::{
    Codec, Coding, GroupEntry, NO_KEY_COLUMN, PageEntry, SECTION_FLAG_PAGED, SectionHeader,
    WHOLE_SECTION_GROUP,
};
use crate::object::{
    EncodedSection, GROUP_ENTRY_LEN, MAX_COLUMNS, MAX_GROUPS, MAX_PAGE_RAW_BYTES, MAX_PAGES,
    ObjectError, PAGE_ENTRY_LEN, SECTION_HEADER_LEN, SectionKind, TimeUnit,
};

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
        self.add_u64_iter_smart(group, column, values.iter().copied(), delta)
    }

    pub fn add_u64_iter_smart<I>(
        &mut self,
        group: u16,
        column: u8,
        values: I,
        delta: bool,
    ) -> Result<(), ObjectError>
    where
        I: ExactSizeIterator<Item = u64> + Clone,
    {
        let mut peek = values.clone();
        if let Some(first) = peek.next()
            && peek.all(|v| v == first)
        {
            return self.add_constant(group, column, first);
        }
        if delta {
            let encoded = encode_varints_delta_iter(values);
            self.add_column_owned(group, column, Coding::VarintDelta, NO_KEY_COLUMN, encoded)
        } else {
            let encoded = encode_varints_iter(values);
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
