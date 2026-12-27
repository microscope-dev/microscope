//! Reads the `microscope.visualizers` custom section from a Wasm binary without
//! compiling or instantiating the module.

use std::collections::BTreeSet;

use crate::{Error, MAX_MODULE_BYTES};

pub const SECTION_NAME: &str = "microscope.visualizers";

const WASM_MAGIC: [u8; 8] = [0x00, b'a', b's', b'm', 0x01, 0x00, 0x00, 0x00];
const MAX_VISUALIZERS_PER_MODULE: usize = 128;

/// Checks whether `name` is a valid visualizer name (`[a-z0-9][a-z0-9_-]{0,63}`,
/// optionally prefixed by `<namespace>/` such as `team/threshold`).
#[must_use]
pub fn is_visualizer_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 128 {
        return false;
    }
    let parts: Vec<&str> = name.split('/').collect();
    if parts.len() > 2 {
        return false;
    }
    parts.into_iter().all(|part| {
        !part.is_empty()
            && part.len() <= 64
            && part
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    })
}

/// Extracts the ordered list of visualizer names from the `microscope.visualizers`
/// custom section of a core Wasm module.
pub fn visualizer_names(wasm: &[u8]) -> Result<Vec<String>, Error> {
    if wasm.len() > MAX_MODULE_BYTES {
        return Err(Error::Module(format!(
            "module is {} bytes, past the {MAX_MODULE_BYTES}-byte limit",
            wasm.len()
        )));
    }
    if wasm.len() < WASM_MAGIC.len() || wasm.get(..8) != Some(&WASM_MAGIC) {
        return Err(Error::Module("not a WebAssembly module".to_owned()));
    }

    let mut cursor = 8_usize;
    let mut found: Option<&[u8]> = None;

    while cursor < wasm.len() {
        let Some(&section_id) = wasm.get(cursor) else {
            return Err(Error::Module("unexpected end of module".to_owned()));
        };
        cursor += 1;
        let size = read_leb_u32(wasm, &mut cursor)? as usize;
        let end = cursor
            .checked_add(size)
            .filter(|&end| end <= wasm.len())
            .ok_or_else(|| Error::Module("section extends past end of module".to_owned()))?;

        if section_id == 0 {
            let mut inner = cursor;
            let name_len = read_leb_u32(wasm, &mut inner)? as usize;
            let name_end = inner
                .checked_add(name_len)
                .filter(|&name_end| name_end <= end)
                .ok_or_else(|| {
                    Error::Module("custom section name extends past section".to_owned())
                })?;
            let name =
                std::str::from_utf8(wasm.get(inner..name_end).ok_or_else(|| {
                    Error::Module("custom section name out of bounds".to_owned())
                })?)
                .map_err(|_| Error::Module("custom section name is not UTF-8".to_owned()))?;
            if name == SECTION_NAME {
                if found.is_some() {
                    return Err(Error::Module(format!(
                        "duplicate `{SECTION_NAME}` custom section"
                    )));
                }
                found = wasm.get(name_end..end);
            }
        }
        cursor = end;
    }

    let Some(payload) = found else {
        return Err(Error::Module(format!(
            "missing `{SECTION_NAME}` custom section"
        )));
    };
    let text = std::str::from_utf8(payload)
        .map_err(|_| Error::Module(format!("`{SECTION_NAME}` custom section is not UTF-8")))?;

    let mut names = Vec::new();
    let mut seen = BTreeSet::new();
    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !is_visualizer_name(trimmed) {
            return Err(Error::Module(format!(
                "invalid visualizer name `{trimmed}` in `{SECTION_NAME}`"
            )));
        }
        if !seen.insert(trimmed.to_owned()) {
            return Err(Error::Module(format!(
                "duplicate visualizer name `{trimmed}` in `{SECTION_NAME}`"
            )));
        }
        if names.len() >= MAX_VISUALIZERS_PER_MODULE {
            return Err(Error::Module(format!(
                "module exports more than {MAX_VISUALIZERS_PER_MODULE} visualizers"
            )));
        }
        names.push(trimmed.to_owned());
    }

    if names.is_empty() {
        return Err(Error::Module(format!(
            "`{SECTION_NAME}` custom section lists no visualizers"
        )));
    }
    Ok(names)
}

fn read_leb_u32(bytes: &[u8], cursor: &mut usize) -> Result<u32, Error> {
    let mut result = 0_u32;
    let mut shift = 0_u32;
    for _ in 0..5 {
        let Some(&byte) = bytes.get(*cursor) else {
            return Err(Error::Module("truncated LEB128 integer".to_owned()));
        };
        *cursor += 1;
        let low = u32::from(byte & 0x7f);
        if shift == 28 && (byte & 0x70) != 0 {
            return Err(Error::Module("LEB128 u32 overflow".to_owned()));
        }
        result |= low << shift;
        if (byte & 0x80) == 0 {
            return Ok(result);
        }
        shift += 7;
    }
    Err(Error::Module("LEB128 u32 exceeded 5 bytes".to_owned()))
}
