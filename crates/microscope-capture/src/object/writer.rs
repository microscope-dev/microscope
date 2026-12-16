use zerocopy::IntoBytes as _;

use super::codec::{self, Codec};
use super::{
    CHECKPOINT_MAGIC, DEFAULT_ZSTD_LEVEL, MAX_OBJECT_BYTES, MAX_PARTS, MAX_SECTIONS, OBJECT_MAGIC,
    OBJECT_VERSION, ObjectError, ObjectHeader, ObjectKind, ObjectLevel, ObjectTrailer,
    PART_ENTRY_LEN, PART_LIST_HEADER_LEN, PART_LIST_MAGIC, PartEntry, PartListHeader, PartMeta,
    PartSpec, PartSpecRef, SECTION_CHECKSUM_LEN, SECTION_ENTRY_LEN, SectionEntry, SectionMeta,
    TRAILER_LEN, TRAILER_MAGIC, derive_key_seed, part_list_checksum, section_checksum,
};

pub struct ObjectWriter {
    header: ObjectHeader,
    kind: ObjectKind,
    level: ObjectLevel,
    created_at: i64,
    writer: u64,
    key_seed: u64,
    flushed_len: u64,
    bytes: Vec<u8>,
    parts: Vec<PartEntry>,
    sections: Vec<SectionEntry>,
    part_metas: Vec<PartMeta>,
}

impl ObjectWriter {
    #[must_use]
    pub fn new(kind: ObjectKind, level: ObjectLevel, created_at: i64, writer: u64) -> Self {
        let key_seed = derive_key_seed(kind, level, created_at, writer);
        Self::with_key_seed(kind, level, created_at, writer, key_seed)
    }

    #[must_use]
    pub fn with_key_seed(
        kind: ObjectKind,
        level: ObjectLevel,
        created_at: i64,
        writer: u64,
        key_seed: u64,
    ) -> Self {
        let header = ObjectHeader {
            magic: OBJECT_MAGIC,
            version: OBJECT_VERSION.into(),
            kind: kind as u8,
            level: level as u8,
            flags: 0.into(),
            created_at: created_at.into(),
            writer: writer.into(),
            key_seed: key_seed.into(),
            reserved: 0.into(),
        };
        let mut bytes = Vec::with_capacity(4096);
        bytes.extend_from_slice(header.as_bytes());
        Self {
            header,
            kind,
            level,
            created_at,
            writer,
            key_seed,
            flushed_len: 0,
            bytes,
            parts: Vec::new(),
            sections: Vec::new(),
            part_metas: Vec::new(),
        }
    }

    #[must_use]
    pub const fn key_seed(&self) -> u64 {
        self.key_seed
    }

    fn current_offset(&self) -> Result<u64, ObjectError> {
        let pending = u64::try_from(self.bytes.len())
            .map_err(|_| ObjectError::Limit("object offset overflow"))?;
        self.flushed_len
            .checked_add(pending)
            .ok_or(ObjectError::Limit("object offset overflow"))
    }

    #[must_use]
    pub const fn part_count(&self) -> usize {
        self.parts.len()
    }

    #[must_use]
    pub const fn written_bytes(&self) -> u64 {
        self.flushed_len.saturating_add(self.bytes.len() as u64)
    }

    pub fn write_checkpoint(&mut self) -> Result<(), ObjectError> {
        let list_off = self.current_offset()?;
        self.append_footer_with_magic(list_off, CHECKPOINT_MAGIC)
    }

    pub fn write_final_footer(&mut self) -> Result<(), ObjectError> {
        let list_off = self.current_offset()?;
        self.append_footer_with_magic(list_off, TRAILER_MAGIC)
    }

    pub fn take_bytes(&mut self) -> Result<Vec<u8>, ObjectError> {
        let next = self.current_offset()?;
        self.flushed_len = next;
        Ok(std::mem::take(&mut self.bytes))
    }

    pub fn add_part(&mut self, spec: &PartSpec) -> Result<(), ObjectError> {
        self.add_part_ref(&PartSpecRef {
            org_id: spec.org_id,
            project_id: spec.project_id,
            starts_at: spec.starts_at,
            ends_at: spec.ends_at,
            signal: spec.signal,
            part: spec.part,
            sections: &spec.sections,
        })
    }

    pub fn add_part_ref(&mut self, spec: &PartSpecRef<'_>) -> Result<(), ObjectError> {
        if self.parts.len() >= MAX_PARTS {
            return Err(ObjectError::Limit("too many parts"));
        }
        if self
            .sections
            .len()
            .checked_add(spec.sections.len())
            .is_none_or(|n| n > MAX_SECTIONS)
        {
            return Err(ObjectError::Limit("too many sections"));
        }
        if spec.starts_at > spec.ends_at {
            return Err(ObjectError::Layout("part starts_at exceeds ends_at".into()));
        }

        let part_index =
            u32::try_from(self.parts.len()).map_err(|_| ObjectError::Limit("too many parts"))?;
        let first_section = u32::try_from(self.sections.len())
            .map_err(|_| ObjectError::Limit("too many sections"))?;
        let byte_start = self.current_offset()?;
        let mut section_metas = Vec::with_capacity(spec.sections.len());
        let part_payload_bytes: usize = spec
            .sections
            .iter()
            .map(|s| s.bytes.len().saturating_add(SECTION_CHECKSUM_LEN))
            .sum();
        self.bytes.reserve(part_payload_bytes);
        self.sections.reserve(spec.sections.len());

        for section in spec.sections {
            let offset = self.current_offset()?;
            let checksum = section_checksum(
                self.key_seed,
                spec.org_id,
                spec.project_id,
                part_index,
                section.kind as u16,
                section.key,
                &section.bytes,
            );
            let total_len = section
                .bytes
                .len()
                .checked_add(SECTION_CHECKSUM_LEN)
                .ok_or(ObjectError::Limit("section exceeds length"))?;
            let stored_len = u32::try_from(total_len)
                .map_err(|_| ObjectError::Limit("section exceeds u32 length"))?;
            self.bytes.extend_from_slice(&section.bytes);
            self.bytes.extend_from_slice(&checksum.to_le_bytes());
            self.sections.push(SectionEntry {
                offset: offset.into(),
                stored_len: stored_len.into(),
                rows: section.rows.into(),
                key: section.key.into(),
                checksum: checksum.into(),
                kind: (section.kind as u16).into(),
                reserved: [0; 6],
            });
            section_metas.push(SectionMeta {
                kind: section.kind as u16,
                key: section.key,
                offset,
                stored_len,
                rows: section.rows,
                checksum,
            });
        }

        let byte_end = self.current_offset()?;
        let byte_len = byte_end - byte_start;
        let section_count = u32::try_from(spec.sections.len())
            .map_err(|_| ObjectError::Limit("too many sections"))?;

        self.parts.push(PartEntry {
            org_id: spec.org_id.into(),
            project_id: spec.project_id.into(),
            starts_at: spec.starts_at.into(),
            ends_at: spec.ends_at.into(),
            byte_start: byte_start.into(),
            byte_len: byte_len.into(),
            first_section: first_section.into(),
            section_count: section_count.into(),
            signal: spec.signal as u8,
            part: spec.part as u8,
            reserved: [0; 6],
        });
        self.part_metas.push(PartMeta {
            part_index,
            org_id: spec.org_id,
            project_id: spec.project_id,
            starts_at: spec.starts_at,
            ends_at: spec.ends_at,
            byte_start,
            byte_len,
            signal: spec.signal,
            part: spec.part,
            sections: section_metas,
        });
        Ok(())
    }

    pub fn build_footer(&self, list_off: u64) -> Result<Vec<u8>, ObjectError> {
        let mut out = Vec::new();
        self.write_footer_into(&mut out, list_off, TRAILER_MAGIC)?;
        Ok(out)
    }

    fn append_footer_with_magic(
        &mut self,
        list_off: u64,
        magic: [u8; 8],
    ) -> Result<(), ObjectError> {
        let mut buf = std::mem::take(&mut self.bytes);
        let res = self.write_footer_into(&mut buf, list_off, magic);
        self.bytes = buf;
        res
    }

    fn write_footer_into(
        &self,
        out: &mut Vec<u8>,
        list_off: u64,
        magic: [u8; 8],
    ) -> Result<(), ObjectError> {
        let list_header = PartListHeader {
            magic: PART_LIST_MAGIC,
            parts: u32::try_from(self.parts.len())
                .map_err(|_| ObjectError::Limit("too many parts"))?
                .into(),
            sections: u32::try_from(self.sections.len())
                .map_err(|_| ObjectError::Limit("too many sections"))?
                .into(),
        };
        let mut raw_list = Vec::with_capacity(
            PART_LIST_HEADER_LEN
                + self.parts.len() * PART_ENTRY_LEN
                + self.sections.len() * SECTION_ENTRY_LEN,
        );
        raw_list.extend_from_slice(list_header.as_bytes());
        raw_list.extend_from_slice(self.parts.as_bytes());
        raw_list.extend_from_slice(self.sections.as_bytes());

        let (codec, stored_list) = codec::compress_stream(&raw_list, DEFAULT_ZSTD_LEVEL)?;
        let list_uncompressed_len = match codec {
            Codec::Raw => 0_u64,
            Codec::Zstd => u64::try_from(raw_list.len())
                .map_err(|_| ObjectError::Limit("part list too large"))?,
        };
        let list_len = u64::try_from(stored_list.len())
            .map_err(|_| ObjectError::Limit("part list too large"))?;
        let list_checksum = part_list_checksum(&self.header, &stored_list);
        let trailer = ObjectTrailer {
            list_off: list_off.into(),
            list_len: list_len.into(),
            list_uncompressed_len: list_uncompressed_len.into(),
            list_checksum: list_checksum.into(),
            magic,
        };

        let footer_len = stored_list.len() + TRAILER_LEN;
        let final_len = list_off
            .checked_add(
                u64::try_from(footer_len).map_err(|_| ObjectError::Limit("footer overflow"))?,
            )
            .ok_or(ObjectError::Limit("object exceeds maximum size"))?;
        if final_len > MAX_OBJECT_BYTES as u64 {
            return Err(ObjectError::Limit("object exceeds maximum size"));
        }
        out.reserve(footer_len);
        out.extend_from_slice(&stored_list);
        out.extend_from_slice(trailer.as_bytes());
        Ok(())
    }

    pub fn finish(mut self) -> Result<(Vec<u8>, Vec<PartMeta>), ObjectError> {
        let list_off = self.current_offset()?;
        self.append_footer_with_magic(list_off, TRAILER_MAGIC)?;

        if self.flushed_len == 0 {
            debug_assert_eq!(self.bytes.get(..8), Some(OBJECT_MAGIC.as_slice()));
            debug_assert_eq!(self.kind as u8, self.bytes[12]);
            debug_assert_eq!(self.level as u8, self.bytes[13]);
            debug_assert_eq!(
                i64::from_le_bytes(self.bytes[16..24].try_into().unwrap_or_default()),
                self.created_at
            );
            debug_assert_eq!(
                u64::from_le_bytes(self.bytes[24..32].try_into().unwrap_or_default()),
                self.writer
            );
            debug_assert_eq!(
                u64::from_le_bytes(self.bytes[32..40].try_into().unwrap_or_default()),
                self.key_seed
            );
        }

        Ok((self.bytes, self.part_metas))
    }
}
