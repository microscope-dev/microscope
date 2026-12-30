//! Generic tagged extension tables stored in `USCOPEIM`.
//!
//! [`TableKind::Extensions`] stores a sorted `rkyv`-archived table mapping
//! 8-byte [`ExtensionTag`] identifiers to opaque extension payloads.

use super::{Builder, Image, ImageError, TableKind};
use crate::extension::ExtensionTag;

#[derive(Debug, Clone, Default, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct ExtensionsBlob {
    pub entries: Vec<ExtensionEntry>,
}

#[derive(Debug, Clone, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct ExtensionEntry {
    pub tag: [u8; 8],
    pub payload: Vec<u8>,
}

pub fn add_to(
    builder: &mut Builder<'_>,
    extensions: &[(ExtensionTag, Vec<u8>)],
) -> Result<(), ImageError> {
    if extensions.is_empty() {
        return Ok(());
    }

    let mut sorted: Vec<&(ExtensionTag, Vec<u8>)> = extensions.iter().collect();
    sorted.sort_by_key(|(tag, _)| *tag);

    let entries = sorted
        .into_iter()
        .map(|(tag, payload)| ExtensionEntry {
            tag: tag.as_bytes(),
            payload: payload.clone(),
        })
        .collect();

    builder.rkyv(TableKind::Extensions, &ExtensionsBlob { entries })?;
    Ok(())
}

#[must_use]
pub fn get(image: &Image, tag: ExtensionTag) -> Option<&[u8]> {
    let blob = image
        .access_rkyv::<ExtensionsBlob>(TableKind::Extensions)
        .ok()??;
    let index = blob
        .entries
        .binary_search_by_key(&tag.as_bytes(), |entry| entry.tag)
        .ok()?;
    blob.entries
        .get(index)
        .map(|entry| entry.payload.as_slice())
}

pub(super) fn validate(image: &Image) -> Result<(), String> {
    let Some(blob) = image.access_rkyv::<ExtensionsBlob>(TableKind::Extensions)? else {
        return Ok(());
    };
    let mut previous: Option<[u8; 8]> = None;

    for (index, entry) in blob.entries.iter().enumerate() {
        if let Some(prev) = previous
            && entry.tag <= prev
        {
            return Err(format!(
                "extension entry {index} tag {:?} is out of order or duplicated",
                entry.tag
            ));
        }
        previous = Some(entry.tag);
    }

    Ok(())
}
