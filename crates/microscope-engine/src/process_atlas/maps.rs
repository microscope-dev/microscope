//! Pure `/proc/<pid>/maps` text/byte-slice parsers and `[vdso]` range locator.

use std::ops::Range;

/// Parsed entry from one line of `/proc/<pid>/maps`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapEntry<'a> {
    pub start: u64,
    pub end: u64,
    pub readable: bool,
    pub writable: bool,
    pub executable: bool,
    pub file_offset: u64,
    pub inode: u64,
    pub path: &'a [u8],
}

/// Parses one line of `/proc/<pid>/maps` (raw bytes, without trailing `\n`).
///
/// Returns `None` if the line is malformed (missing fields, invalid hex bounds/offset,
/// or non-numeric inode).
#[must_use]
pub fn parse_maps_line(line: &[u8]) -> Option<MapEntry<'_>> {
    let mut fields = line.splitn(6, |byte| *byte == b' ');
    let (Some(range), Some(permissions), Some(offset), Some(_device), Some(inode)) = (
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
        fields.next(),
    ) else {
        return None;
    };

    let path = fields.next().unwrap_or_default().trim_ascii_start();
    let hex = |text: &[u8]| u64::from_str_radix(std::str::from_utf8(text).ok()?, 16).ok();
    let mut bounds = range.splitn(2, |byte| *byte == b'-');
    let (Some(start), Some(end), Some(file_offset)) = (
        bounds.next().and_then(hex),
        bounds.next().and_then(hex),
        hex(offset),
    ) else {
        return None;
    };

    let inode = std::str::from_utf8(inode).ok()?.parse().ok()?;
    Some(MapEntry {
        start,
        end,
        readable: permissions.first() == Some(&b'r'),
        writable: permissions.get(1) == Some(&b'w'),
        executable: permissions.get(2) == Some(&b'x'),
        file_offset,
        inode,
        path,
    })
}

/// Iterates over every non-empty line of `/proc/<pid>/maps`, yielding `Ok(MapEntry)`
/// or `Err(raw_line)` on malformed lines so strict callers can report errors while
/// tolerant callers can `.filter_map(Result::ok)`.
pub fn parse_maps_lines(maps: &[u8]) -> impl Iterator<Item = Result<MapEntry<'_>, &[u8]>> {
    maps.split(|&byte| byte == b'\n')
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
        .filter(|line| !line.is_empty())
        .map(|line| parse_maps_line(line).ok_or(line))
}

/// Finds the contiguous `[vdso]` virtual-address range inside `/proc/<pid>/maps` text.
#[cfg_attr(
    not(target_os = "linux"),
    expect(dead_code, reason = "used by Linux own_vdso and unit tests")
)]
#[must_use]
pub fn vdso_mapping(maps: &str) -> Option<Range<u64>> {
    let mut mapping: Option<Range<u64>> = None;
    for entry in parse_maps_lines(maps.as_bytes()).filter_map(Result::ok) {
        if entry.path != b"[vdso]" {
            continue;
        }
        match &mut mapping {
            None => mapping = Some(entry.start..entry.end),
            Some(existing) if existing.end == entry.start => existing.end = entry.end,
            Some(_) => break,
        }
    }
    mapping
}
