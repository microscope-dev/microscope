//! Generic tagged extension tables stored in `USCOPEIM`.
//!
//! Each entry in [`TableKind::ExtensionEntries`] maps an 8-byte
//! [`ExtensionTag`] to a byte range within [`TableKind::ExtensionBytes`].

use zerocopy::little_endian::U64;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

use super::{Builder, Image, Record, TableKind};
use crate::extension::ExtensionTag;

#[repr(C)]
#[derive(Debug, Clone, Copy, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
pub struct ExtensionEntryRecord {
    pub tag: [u8; 8],
    pub offset: U64,
    pub length: U64,
}

const _: () = assert!(size_of::<ExtensionEntryRecord>() == 24);

impl Record for ExtensionEntryRecord {
    const KIND: TableKind = TableKind::ExtensionEntries;
}

pub fn add_to(builder: &mut Builder<'_>, extensions: &[(ExtensionTag, Vec<u8>)]) {
    let mut sorted: Vec<&(ExtensionTag, Vec<u8>)> = extensions.iter().collect();
    sorted.sort_by_key(|(tag, _)| *tag);

    let mut entries = Vec::with_capacity(sorted.len());
    let mut bytes = Vec::new();
    for (tag, payload) in sorted {
        let offset = bytes.len() as u64;
        let length = payload.len() as u64;
        entries.push(ExtensionEntryRecord {
            tag: tag.as_bytes(),
            offset: offset.into(),
            length: length.into(),
        });
        bytes.extend_from_slice(payload);
    }

    builder.owned_table(entries);
    builder.bytes(TableKind::ExtensionBytes, bytes);
}

#[must_use]
pub fn get(image: &Image, tag: ExtensionTag) -> Option<&[u8]> {
    let entries: &[ExtensionEntryRecord] = image.table();
    let index = entries
        .binary_search_by_key(&tag.as_bytes(), |entry| entry.tag)
        .ok()?;
    let entry = entries.get(index)?;
    let start = usize::try_from(entry.offset.get()).ok()?;
    let len = usize::try_from(entry.length.get()).ok()?;
    let end = start.checked_add(len)?;
    image.bytes(TableKind::ExtensionBytes).get(start..end)
}

pub(super) fn validate(image: &Image) -> Result<(), String> {
    let entries: &[ExtensionEntryRecord] = image.table();
    let payload_len = image.bytes(TableKind::ExtensionBytes).len() as u64;
    let mut previous: Option<[u8; 8]> = None;

    for (index, entry) in entries.iter().enumerate() {
        if let Some(prev) = previous
            && entry.tag <= prev
        {
            return Err(format!(
                "extension entry {index} tag {:?} is out of order or duplicated",
                entry.tag
            ));
        }
        previous = Some(entry.tag);

        let end = entry
            .offset
            .get()
            .checked_add(entry.length.get())
            .ok_or_else(|| format!("extension entry {index} overflows payload bounds"))?;
        if end > payload_len {
            return Err(format!(
                "extension entry {index} range {}..{end} exceeds {payload_len} extension bytes",
                entry.offset.get()
            ));
        }
    }

    Ok(())
}
