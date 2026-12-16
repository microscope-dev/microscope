use zerocopy::FromBytes as _;

use super::codec::{self, Codec, DecodeBudget};
use super::{
    CHECKPOINT_MAGIC, MAX_OBJECT_BYTES, MAX_PART_LIST_RAW_BYTES, MAX_PARTS, MAX_SECTIONS,
    OBJECT_HEADER_LEN, OBJECT_MAGIC, OBJECT_VERSION, ObjectError, ObjectHeader, ObjectKind,
    ObjectLevel, ObjectTrailer, PART_ENTRY_LEN, PART_LIST_HEADER_LEN, PART_LIST_MAGIC, PartEntry,
    PartKind, PartListHeader, PartMeta, RawSection, SECTION_CHECKSUM_LEN, SECTION_ENTRY_LEN,
    SECTION_HEADER_LEN, SectionEntry, SectionKind, SectionMeta, Signal, TRAILER_LEN, TRAILER_MAGIC,
    part_list_checksum, section_checksum,
};

#[derive(Debug)]
pub struct ObjectReader<'a> {
    bytes: &'a [u8],
    pub kind: ObjectKind,
    pub level: ObjectLevel,
    pub created_at: i64,
    pub writer: u64,
    pub key_seed: u64,
    parts: Vec<PartMeta>,
    pub truncated: bool,
}

impl<'a> ObjectReader<'a> {
    pub fn open(bytes: &'a [u8]) -> Result<Self, ObjectError> {
        Self::open_inner(bytes, false, true)
    }

    /// Opens an object and, if the final `TRAILER_MAGIC` is missing, scans
    /// backward for the last valid `CHECKPOINT_MAGIC` whose part list and
    /// section checksums all verify.
    pub fn open_recoverable(bytes: &'a [u8]) -> Result<Self, ObjectError> {
        Self::open_inner(bytes, true, true)
    }

    pub fn open_unverified(bytes: &'a [u8]) -> Result<Self, ObjectError> {
        Self::open_inner(bytes, true, false)
    }

    fn open_inner(
        bytes: &'a [u8],
        allow_recovery: bool,
        verify_checksum: bool,
    ) -> Result<Self, ObjectError> {
        if bytes.len() > MAX_OBJECT_BYTES {
            return Err(ObjectError::Limit("object exceeds maximum size"));
        }

        if bytes.len() < OBJECT_HEADER_LEN {
            return Err(ObjectError::Truncated);
        }

        let header = parse_object_header(bytes)?;
        let kind =
            ObjectKind::from_number(header.kind).ok_or_else(|| ObjectError::UnknownValue {
                what: "object kind",
                value: u64::from(header.kind),
            })?;
        let level =
            ObjectLevel::from_number(header.level).ok_or_else(|| ObjectError::UnknownValue {
                what: "object level",
                value: u64::from(header.level),
            })?;
        let key_seed = header.key_seed.get();

        if bytes.len() < OBJECT_HEADER_LEN + PART_LIST_HEADER_LEN + TRAILER_LEN {
            return Err(ObjectError::Truncated);
        }

        let trailer_start = bytes.len() - TRAILER_LEN;
        let eof_trailer = ObjectTrailer::read_from_bytes(
            bytes.get(trailer_start..).ok_or(ObjectError::Truncated)?,
        )
        .map_err(|_| ObjectError::Truncated)?;

        let recovery_budget = DecodeBudget::new(MAX_PART_LIST_RAW_BYTES);
        let (parts, truncated) = if eof_trailer.magic == TRAILER_MAGIC {
            let parts = decode_trailer_parts(
                bytes,
                trailer_start,
                &eof_trailer,
                &header,
                kind,
                verify_checksum,
                &recovery_budget,
            )?;
            (parts, false)
        } else if allow_recovery {
            let parts =
                recover_last_checkpoint(bytes, &header, kind, verify_checksum, &recovery_budget)?;
            (parts, true)
        } else {
            return Err(ObjectError::BadMagic);
        };

        Ok(Self {
            bytes,
            kind,
            level,
            created_at: header.created_at.get(),
            writer: header.writer.get(),
            key_seed,
            parts,
            truncated,
        })
    }

    #[must_use]
    pub fn parts(&self) -> &[PartMeta] {
        &self.parts
    }

    pub fn part_sections(
        &self,
        part_index: usize,
        expected_org: Option<u64>,
    ) -> Result<Vec<RawSection<'a>>, ObjectError> {
        self.part_sections_checked(part_index, expected_org, None)
    }

    pub fn part_sections_checked(
        &self,
        part_index: usize,
        expected_org: Option<u64>,
        expected_project: Option<u64>,
    ) -> Result<Vec<RawSection<'a>>, ObjectError> {
        self.part_sections_where(part_index, expected_org, expected_project, |_, _| true)
    }

    /// Returns verified sections for `part_index` matching `include`, skipping checksum work
    /// for unneeded sections.
    pub fn part_sections_where(
        &self,
        part_index: usize,
        expected_org: Option<u64>,
        expected_project: Option<u64>,
        include: impl Fn(SectionKind, u64) -> bool,
    ) -> Result<Vec<RawSection<'a>>, ObjectError> {
        let part = self
            .parts
            .get(part_index)
            .ok_or_else(|| ObjectError::Layout(format!("part {part_index} is out of bounds")))?;
        if let Some(expected) = expected_org
            && part.org_id != expected
        {
            return Err(ObjectError::OrgMismatch {
                expected,
                found: part.org_id,
            });
        }
        if let Some(expected) = expected_project
            && part.project_id != expected
        {
            return Err(ObjectError::ProjectMismatch {
                expected,
                found: part.project_id,
            });
        }

        let mut out = Vec::with_capacity(part.sections.len());
        for entry in &part.sections {
            let kind =
                SectionKind::from_number(entry.kind).ok_or_else(|| ObjectError::UnknownValue {
                    what: "section kind",
                    value: u64::from(entry.kind),
                })?;
            if !include(kind, entry.key) {
                continue;
            }
            out.push(verify_section_slice(
                self.bytes,
                0,
                entry,
                self.key_seed,
                part.org_id,
                part.project_id,
                part.part_index,
            )?);
        }

        Ok(out)
    }

    pub fn part_sections_unverified(
        &self,
        part_index: usize,
    ) -> Result<Vec<RawSection<'a>>, ObjectError> {
        let part = self
            .parts
            .get(part_index)
            .ok_or_else(|| ObjectError::Layout(format!("part {part_index} is out of bounds")))?;
        let mut out = Vec::with_capacity(part.sections.len());
        for entry in &part.sections {
            out.push(extract_section_slice_unverified(self.bytes, 0, entry)?);
        }
        Ok(out)
    }

    pub fn read_section(
        &self,
        part: &PartMeta,
        entry: &SectionMeta,
    ) -> Result<RawSection<'a>, ObjectError> {
        verify_section_slice(
            self.bytes,
            0,
            entry,
            self.key_seed,
            part.org_id,
            part.project_id,
            part.part_index,
        )
    }
}

/// Metadata parsed from an object's 48-byte header and 40-byte EOF trailer.
///
/// Allows callers to fetch only the compressed `PartList` byte range from
/// object storage instead of downloading the entire object.
#[derive(Debug, Clone, Copy)]
pub struct ObjectFooterMeta {
    pub key_seed: u64,
    pub kind: ObjectKind,
    pub level: ObjectLevel,
    pub list_off: u64,
    pub list_len: u64,
    list_uncompressed_len: u64,
    list_checksum: u64,
    header: ObjectHeader,
}

impl ObjectFooterMeta {
    pub fn parse(
        header_bytes: &[u8],
        trailer_bytes: &[u8],
        object_size: u64,
    ) -> Result<Self, ObjectError> {
        if object_size > MAX_OBJECT_BYTES as u64 {
            return Err(ObjectError::Limit("object exceeds maximum size"));
        }
        if object_size < (OBJECT_HEADER_LEN + PART_LIST_HEADER_LEN + TRAILER_LEN) as u64 {
            return Err(ObjectError::Truncated);
        }
        let header = parse_object_header(header_bytes)?;
        let kind =
            ObjectKind::from_number(header.kind).ok_or_else(|| ObjectError::UnknownValue {
                what: "object kind",
                value: u64::from(header.kind),
            })?;
        let level =
            ObjectLevel::from_number(header.level).ok_or_else(|| ObjectError::UnknownValue {
                what: "object level",
                value: u64::from(header.level),
            })?;
        let trailer =
            ObjectTrailer::read_from_bytes(trailer_bytes).map_err(|_| ObjectError::Truncated)?;
        if trailer.magic != TRAILER_MAGIC {
            return Err(ObjectError::BadMagic);
        }
        let list_off = trailer.list_off.get();
        let list_len = trailer.list_len.get();
        let trailer_start = object_size - TRAILER_LEN as u64;
        let list_end = list_off
            .checked_add(list_len)
            .ok_or(ObjectError::Limit("part list end overflow"))?;
        if list_off < OBJECT_HEADER_LEN as u64 || list_end != trailer_start {
            return Err(ObjectError::Truncated);
        }
        Ok(Self {
            key_seed: header.key_seed.get(),
            kind,
            level,
            list_off,
            list_len,
            list_uncompressed_len: trailer.list_uncompressed_len.get(),
            list_checksum: trailer.list_checksum.get(),
            header,
        })
    }

    pub fn decode_part_list(&self, stored_list: &[u8]) -> Result<Vec<PartMeta>, ObjectError> {
        if stored_list.len() as u64 != self.list_len {
            return Err(ObjectError::Truncated);
        }
        let budget = DecodeBudget::new(MAX_PART_LIST_RAW_BYTES);
        let parts = parse_stored_part_list_inner(
            stored_list,
            self.list_uncompressed_len,
            self.list_checksum,
            &self.header,
            self.list_off,
            MAX_PARTS,
            true,
            &budget,
        )?;
        if self.kind == ObjectKind::Post && parts.is_empty() {
            return Err(ObjectError::Layout(
                "post object must have at least 1 part".into(),
            ));
        }
        Ok(parts)
    }
}

const MAX_RECOVERY_ATTEMPTS: usize = 64;

fn decode_trailer_parts(
    bytes: &[u8],
    trailer_start: usize,
    trailer: &ObjectTrailer,
    header: &ObjectHeader,
    kind: ObjectKind,
    verify_checksum: bool,
    budget: &DecodeBudget,
) -> Result<Vec<PartMeta>, ObjectError> {
    let list_off = usize::try_from(trailer.list_off.get())
        .map_err(|_| ObjectError::Limit("part list offset overflow"))?;
    let list_len = usize::try_from(trailer.list_len.get())
        .map_err(|_| ObjectError::Limit("part list length overflow"))?;
    let list_end = list_off
        .checked_add(list_len)
        .ok_or(ObjectError::Limit("part list end overflow"))?;
    if list_off < OBJECT_HEADER_LEN || list_end != trailer_start {
        return Err(ObjectError::Truncated);
    }

    let stored_list = bytes
        .get(list_off..list_end)
        .ok_or(ObjectError::Truncated)?;
    let parts = parse_stored_part_list_inner(
        stored_list,
        trailer.list_uncompressed_len.get(),
        trailer.list_checksum.get(),
        header,
        list_off as u64,
        MAX_PARTS,
        verify_checksum,
        budget,
    )?;
    if kind == ObjectKind::Post && parts.is_empty() {
        return Err(ObjectError::Layout(
            "post object must have at least 1 part".into(),
        ));
    }
    Ok(parts)
}

fn recover_last_checkpoint(
    bytes: &[u8],
    header: &ObjectHeader,
    kind: ObjectKind,
    verify_checksum: bool,
    budget: &DecodeBudget,
) -> Result<Vec<PartMeta>, ObjectError> {
    let key_seed = header.key_seed.get();
    let mut search_end = bytes.len();
    let mut attempts = 0_usize;
    while search_end >= OBJECT_HEADER_LEN + TRAILER_LEN && attempts < MAX_RECOVERY_ATTEMPTS {
        let Some(pos) = memchr::memmem::rfind(&bytes[..search_end], &CHECKPOINT_MAGIC) else {
            break;
        };
        attempts += 1;
        let before = budget.remaining();
        if let Some(trailer_start) = pos.checked_sub(TRAILER_LEN - TRAILER_MAGIC.len())
            && trailer_start >= OBJECT_HEADER_LEN
            && let Some(trailer_slice) = bytes.get(trailer_start..trailer_start + TRAILER_LEN)
            && let Ok(trailer) = ObjectTrailer::read_from_bytes(trailer_slice)
            && let Ok(parts) = decode_trailer_parts(
                bytes,
                trailer_start,
                &trailer,
                header,
                kind,
                verify_checksum,
                budget,
            )
        {
            let mut all_ok = true;
            for part in &parts {
                for sec in &part.sections {
                    let ok = if verify_checksum {
                        verify_section_slice(
                            bytes,
                            0,
                            sec,
                            key_seed,
                            part.org_id,
                            part.project_id,
                            part.part_index,
                        )
                        .is_ok()
                    } else {
                        extract_section_slice_unverified(bytes, 0, sec).is_ok()
                    };
                    if !ok {
                        all_ok = false;
                        break;
                    }
                }
                if !all_ok {
                    break;
                }
            }
            if all_ok {
                return Ok(parts);
            }
        }
        budget.release(before.saturating_sub(budget.remaining()));
        search_end = pos;
    }

    Err(ObjectError::Truncated)
}

fn extract_section_slice_unverified<'a>(
    slice: &'a [u8],
    slice_base_offset: u64,
    entry: &SectionMeta,
) -> Result<RawSection<'a>, ObjectError> {
    let kind = SectionKind::from_number(entry.kind).ok_or_else(|| ObjectError::UnknownValue {
        what: "section kind",
        value: u64::from(entry.kind),
    })?;
    let rel_start = entry
        .offset
        .checked_sub(slice_base_offset)
        .ok_or_else(|| ObjectError::Layout("section offset precedes slice".into()))?;
    let start =
        usize::try_from(rel_start).map_err(|_| ObjectError::Limit("section offset overflow"))?;
    let end = start
        .checked_add(entry.stored_len as usize)
        .ok_or(ObjectError::Limit("section end overflow"))?;
    let full = slice.get(start..end).ok_or(ObjectError::Truncated)?;
    if full.len() < SECTION_HEADER_LEN + SECTION_CHECKSUM_LEN {
        return Err(ObjectError::Truncated);
    }

    let body_len = full.len() - SECTION_CHECKSUM_LEN;
    let body = full.get(..body_len).ok_or(ObjectError::Truncated)?;
    Ok(RawSection {
        kind,
        key: entry.key,
        rows: entry.rows,
        checksum: entry.checksum,
        bytes: body,
    })
}

pub fn verify_section_slice<'a>(
    slice: &'a [u8],
    slice_base_offset: u64,
    entry: &SectionMeta,
    key_seed: u64,
    org_id: u64,
    project_id: u64,
    part_index: u32,
) -> Result<RawSection<'a>, ObjectError> {
    let kind = SectionKind::from_number(entry.kind).ok_or_else(|| ObjectError::UnknownValue {
        what: "section kind",
        value: u64::from(entry.kind),
    })?;
    let rel_start = entry
        .offset
        .checked_sub(slice_base_offset)
        .ok_or_else(|| ObjectError::Layout("section offset precedes slice".into()))?;
    let start =
        usize::try_from(rel_start).map_err(|_| ObjectError::Limit("section offset overflow"))?;
    let end = start
        .checked_add(entry.stored_len as usize)
        .ok_or(ObjectError::Limit("section end overflow"))?;
    let full = slice.get(start..end).ok_or(ObjectError::Truncated)?;
    if full.len() < SECTION_HEADER_LEN + SECTION_CHECKSUM_LEN {
        return Err(ObjectError::Truncated);
    }

    let body_len = full.len() - SECTION_CHECKSUM_LEN;
    let body = full.get(..body_len).ok_or(ObjectError::Truncated)?;
    let trailer_bytes: [u8; 8] = full
        .get(body_len..)
        .and_then(|s| s.try_into().ok())
        .ok_or(ObjectError::Truncated)?;
    let trailer_checksum = u64::from_le_bytes(trailer_bytes);

    let computed = section_checksum(
        key_seed, org_id, project_id, part_index, entry.kind, entry.key, body,
    );
    if computed != trailer_checksum || computed != entry.checksum {
        return Err(ObjectError::Checksum { what: "section" });
    }

    Ok(RawSection {
        kind,
        key: entry.key,
        rows: entry.rows,
        checksum: computed,
        bytes: body,
    })
}

pub fn parse_object_header(bytes: &[u8]) -> Result<ObjectHeader, ObjectError> {
    let header = ObjectHeader::read_from_bytes(
        bytes
            .get(..OBJECT_HEADER_LEN)
            .ok_or(ObjectError::Truncated)?,
    )
    .map_err(|_| ObjectError::Truncated)?;
    if header.magic != OBJECT_MAGIC {
        return Err(ObjectError::BadMagic);
    }
    let version = header.version.get();
    if version != OBJECT_VERSION {
        return Err(ObjectError::UnsupportedVersion(version));
    }
    if header.flags.get() != 0 || header.reserved.get() != 0 {
        return Err(ObjectError::NonZeroReserved("object header"));
    }
    if ObjectKind::from_number(header.kind).is_none() {
        return Err(ObjectError::UnknownValue {
            what: "object kind",
            value: u64::from(header.kind),
        });
    }
    if ObjectLevel::from_number(header.level).is_none() {
        return Err(ObjectError::UnknownValue {
            what: "object level",
            value: u64::from(header.level),
        });
    }
    Ok(header)
}

pub fn parse_trailer(bytes: &[u8]) -> Result<ObjectTrailer, ObjectError> {
    if bytes.len() < TRAILER_LEN {
        return Err(ObjectError::Truncated);
    }
    let trailer_start = bytes.len() - TRAILER_LEN;
    let trailer =
        ObjectTrailer::read_from_bytes(bytes.get(trailer_start..).ok_or(ObjectError::Truncated)?)
            .map_err(|_| ObjectError::Truncated)?;
    if trailer.magic != TRAILER_MAGIC {
        return Err(ObjectError::BadMagic);
    }
    Ok(trailer)
}

pub fn parse_stored_part_list(
    stored_list: &[u8],
    uncompressed_len: u64,
    expected_checksum: u64,
    header: &ObjectHeader,
    data_end: u64,
    max_parts: usize,
) -> Result<Vec<PartMeta>, ObjectError> {
    let budget = DecodeBudget::new(MAX_PART_LIST_RAW_BYTES);
    parse_stored_part_list_inner(
        stored_list,
        uncompressed_len,
        expected_checksum,
        header,
        data_end,
        max_parts,
        true,
        &budget,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper sharing validation and recovery decode budget across part-list readers"
)]
fn parse_stored_part_list_inner(
    stored_list: &[u8],
    uncompressed_len: u64,
    expected_checksum: u64,
    header: &ObjectHeader,
    data_end: u64,
    max_parts: usize,
    verify_checksum: bool,
    budget: &DecodeBudget,
) -> Result<Vec<PartMeta>, ObjectError> {
    if verify_checksum && part_list_checksum(header, stored_list) != expected_checksum {
        return Err(ObjectError::Checksum { what: "part list" });
    }

    let raw = if uncompressed_len == 0 {
        if stored_list.len() > MAX_PART_LIST_RAW_BYTES {
            return Err(ObjectError::Limit("part list exceeds maximum size"));
        }
        budget.take(stored_list.len())?;
        std::borrow::Cow::Borrowed(stored_list)
    } else {
        let expected = usize::try_from(uncompressed_len)
            .map_err(|_| ObjectError::Limit("part list uncompressed length overflow"))?;
        if expected > MAX_PART_LIST_RAW_BYTES {
            return Err(ObjectError::Limit("part list exceeds maximum size"));
        }
        let decompressed =
            codec::decompress_exact_budgeted(Codec::Zstd, stored_list, expected, budget)?;
        std::borrow::Cow::Owned(decompressed)
    };

    parse_part_list_bounded(&raw, data_end, max_parts)
}

#[expect(
    clippy::too_many_lines,
    reason = "validates part entries and section descriptors together"
)]
fn parse_part_list_bounded(
    list_bytes: &[u8],
    data_end: u64,
    max_parts: usize,
) -> Result<Vec<PartMeta>, ObjectError> {
    let header = PartListHeader::read_from_bytes(
        list_bytes
            .get(..PART_LIST_HEADER_LEN)
            .ok_or(ObjectError::Truncated)?,
    )
    .map_err(|_| ObjectError::Truncated)?;
    if header.magic != PART_LIST_MAGIC {
        return Err(ObjectError::BadMagic);
    }

    let part_count = header.parts.get() as usize;
    let section_count = header.sections.get() as usize;
    if part_count > max_parts {
        return Err(ObjectError::Limit("too many parts"));
    }

    if section_count > MAX_SECTIONS {
        return Err(ObjectError::Limit("too many sections"));
    }

    let parts_bytes_len = part_count
        .checked_mul(PART_ENTRY_LEN)
        .ok_or(ObjectError::Limit("part list size overflow"))?;
    let sections_bytes_len = section_count
        .checked_mul(SECTION_ENTRY_LEN)
        .ok_or(ObjectError::Limit("section list size overflow"))?;
    let expected_len = PART_LIST_HEADER_LEN
        .checked_add(parts_bytes_len)
        .and_then(|n| n.checked_add(sections_bytes_len))
        .ok_or(ObjectError::Limit("part list size overflow"))?;
    if list_bytes.len() != expected_len {
        return Err(ObjectError::Layout(
            "part list length disagrees with entry counts".into(),
        ));
    }

    let part_entries = <[PartEntry]>::ref_from_bytes(
        list_bytes
            .get(PART_LIST_HEADER_LEN..PART_LIST_HEADER_LEN + parts_bytes_len)
            .ok_or(ObjectError::Truncated)?,
    )
    .map_err(|_| ObjectError::Truncated)?;
    let section_entries = <[SectionEntry]>::ref_from_bytes(
        list_bytes
            .get(PART_LIST_HEADER_LEN + parts_bytes_len..)
            .ok_or(ObjectError::Truncated)?,
    )
    .map_err(|_| ObjectError::Truncated)?;

    let mut out = Vec::with_capacity(part_count);
    let mut prev_end_sec = 0_usize;
    let mut prev_part_end = OBJECT_HEADER_LEN as u64;
    for (idx, part) in part_entries.iter().enumerate() {
        if part.reserved != [0; 6] {
            return Err(ObjectError::NonZeroReserved("part entry"));
        }

        let signal = Signal::from_number(part.signal).ok_or_else(|| ObjectError::UnknownValue {
            what: "signal",
            value: u64::from(part.signal),
        })?;
        let part_kind =
            PartKind::from_number(part.part).ok_or_else(|| ObjectError::UnknownValue {
                what: "part kind",
                value: u64::from(part.part),
            })?;
        let starts_at = part.starts_at.get();
        let ends_at = part.ends_at.get();
        if starts_at > ends_at {
            return Err(ObjectError::Layout("part starts_at exceeds ends_at".into()));
        }

        let byte_start = part.byte_start.get();
        let byte_len = part.byte_len.get();
        let byte_end = byte_start
            .checked_add(byte_len)
            .ok_or(ObjectError::Limit("part byte range overflow"))?;
        if byte_start < prev_part_end || byte_end > data_end {
            return Err(ObjectError::Layout(
                "part byte range is out of bounds or overlaps previous part".into(),
            ));
        }
        prev_part_end = byte_end;

        let first = part.first_section.get() as usize;
        let count = part.section_count.get() as usize;
        if first < prev_end_sec {
            return Err(ObjectError::Layout(
                "part section ranges overlap or are out of order".into(),
            ));
        }
        let end_sec = first
            .checked_add(count)
            .ok_or(ObjectError::Limit("section range overflow"))?;
        let slice = section_entries
            .get(first..end_sec)
            .ok_or_else(|| ObjectError::Layout("part section indices are out of bounds".into()))?;
        prev_end_sec = end_sec;

        let mut sections = Vec::with_capacity(count);
        let mut prev_sec_end = byte_start;
        for sec in slice {
            if sec.reserved != [0; 6] {
                return Err(ObjectError::NonZeroReserved("section entry"));
            }

            let sec_offset = sec.offset.get();
            let sec_len = u64::from(sec.stored_len.get());
            let sec_end = sec_offset
                .checked_add(sec_len)
                .ok_or(ObjectError::Limit("section byte range overflow"))?;
            if sec_offset < prev_sec_end || sec_end > byte_end {
                return Err(ObjectError::Layout(
                    "section byte range lies outside its part or overlaps previous section".into(),
                ));
            }
            prev_sec_end = sec_end;

            sections.push(SectionMeta {
                kind: sec.kind.get(),
                key: sec.key.get(),
                offset: sec_offset,
                stored_len: sec.stored_len.get(),
                rows: sec.rows.get(),
                checksum: sec.checksum.get(),
            });
        }

        let part_index =
            u32::try_from(idx).map_err(|_| ObjectError::Limit("part index overflow"))?;
        out.push(PartMeta {
            part_index,
            org_id: part.org_id.get(),
            project_id: part.project_id.get(),
            starts_at,
            ends_at,
            byte_start,
            byte_len,
            signal,
            part: part_kind,
            sections,
        });
    }

    Ok(out)
}
