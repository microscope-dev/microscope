//! Compact on-disk cache mapping sampled PCs to symbolized [`OwnedLine`] lists.
//!
//! Used by demand-driven DWARF symbolication so repeated `record` and
//! `report --disassemble` runs against an unchanged binary avoid re-inflating
//! compressed DWARF sections.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use foldhash::HashMap;

use super::{ImageCache, Key, TEMPORARY, WRITES, WriteError, report};
use crate::ImageAddress;
use crate::capture::records::role_of;
use crate::profiler::OwnedLine;

pub(super) const SYMBOLS_SUFFIX: &str = ".symbols";

const MAGIC: &[u8; 8] = b"MSYM\0\0\0\x01";
const HEADER_LEN: usize = 8 + 16;
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_STRINGS: usize = 512 * 1024;
pub const MAX_CACHED_PCS: usize = 65_536;
const NO_STRING: u32 = u32::MAX;

impl ImageCache {
    fn symbols_path(&self, key: Key) -> PathBuf {
        self.directory.join(format!("{key}{SYMBOLS_SUFFIX}"))
    }

    /// Reads cached per-PC symbol lines for `key`, discarding corrupt files.
    #[must_use]
    pub(crate) fn get_symbols(&self, key: Key) -> Option<BTreeMap<ImageAddress, Vec<OwnedLine>>> {
        let path = self.symbols_path(key);
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => {
                report(format_args!("cannot read {}: {error}", path.display()));
                return None;
            }
        };

        let metadata = match file.metadata() {
            Ok(metadata) => metadata,
            Err(error) => {
                report(format_args!("cannot stat {}: {error}", path.display()));
                return None;
            }
        };

        if !metadata.is_file()
            || metadata.len() > MAX_FILE_BYTES
            || metadata.uid() != nix::unistd::geteuid().as_raw()
            || (metadata.permissions().mode() & 0o022) != 0
        {
            return None;
        }

        let stamp = (metadata.dev(), metadata.ino());
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
            Err(error) => {
                report(format_args!("cannot read {}: {error}", path.display()));
                return None;
            }
        };

        let _ = nix::sys::stat::utimensat(
            nix::fcntl::AT_FDCWD,
            &path,
            &nix::sys::time::TimeSpec::UTIME_NOW,
            &nix::sys::time::TimeSpec::UTIME_NOW,
            nix::sys::stat::UtimensatFlags::FollowSymlink,
        );

        decode_symbols(&bytes).or_else(|| {
            report(format_args!(
                "symbol cache: removing corrupt {}",
                path.display()
            ));
            let same = std::fs::symlink_metadata(&path)
                .is_ok_and(|meta| (meta.dev(), meta.ino()) == stamp);
            if same {
                let _ = std::fs::remove_file(&path);
            }
            None
        })
    }

    /// Atomically writes cached per-PC symbol lines for `key`, evicting older
    /// cache entries as needed to stay within cache capacity.
    pub(crate) fn put_symbols(
        &self,
        key: Key,
        lines: &BTreeMap<ImageAddress, Vec<OwnedLine>>,
    ) -> Result<(), WriteError> {
        let failed = |error| WriteError {
            key,
            directory: self.directory.clone(),
            error,
        };

        let encoded = encode_symbols(lines);
        let length = encoded.len() as u64;
        if length > MAX_FILE_BYTES {
            return Ok(());
        }

        self.evict(self.capacity.saturating_sub(length), false)
            .map_err(failed)?;

        let temporary = self.directory.join(format!(
            ".{key}.{}.{}{TEMPORARY}",
            std::process::id(),
            WRITES.fetch_add(1, Ordering::Relaxed)
        ));
        let written = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
            .and_then(|mut file| file.write_all(&encoded))
            .and_then(|()| std::fs::rename(&temporary, self.symbols_path(key)));
        if let Err(error) = written {
            let _ = std::fs::remove_file(&temporary);
            return Err(failed(error));
        }

        Ok(())
    }
}

/// Merges `fresh` into `existing` while capping the total entry count to
/// [`MAX_CACHED_PCS`], always retaining every newly symbolized PC in `fresh`.
pub fn merge_capped(
    mut existing: BTreeMap<ImageAddress, Vec<OwnedLine>>,
    fresh: &BTreeMap<ImageAddress, Vec<OwnedLine>>,
) -> BTreeMap<ImageAddress, Vec<OwnedLine>> {
    if fresh.len() >= MAX_CACHED_PCS {
        return fresh
            .iter()
            .take(MAX_CACHED_PCS)
            .map(|(&pc, lines)| (pc, lines.clone()))
            .collect();
    }

    for (&pc, lines) in fresh {
        existing.insert(pc, lines.clone());
    }

    if existing.len() > MAX_CACHED_PCS {
        let excess = existing.len() - MAX_CACHED_PCS;
        let to_drop: Vec<ImageAddress> = existing
            .keys()
            .copied()
            .filter(|pc| !fresh.contains_key(pc))
            .take(excess)
            .collect();
        for pc in to_drop {
            existing.remove(&pc);
        }
    }

    existing
}

fn encode_symbols<'a>(lines: &'a BTreeMap<ImageAddress, Vec<OwnedLine>>) -> Vec<u8> {
    let mut strings: Vec<&'a str> = Vec::new();
    let mut intern: HashMap<&'a str, u32> = HashMap::default();
    let mut intern_str = |s: &'a str| -> u32 {
        if let Some(&idx) = intern.get(s) {
            return idx;
        }
        let idx = u32::try_from(strings.len()).unwrap_or(NO_STRING - 1);
        strings.push(s);
        intern.insert(s, idx);
        idx
    };

    let mut entries = Vec::with_capacity(lines.len().min(MAX_CACHED_PCS));
    for (&pc, pc_lines) in lines.iter().take(MAX_CACHED_PCS) {
        let mut encoded_lines = Vec::with_capacity(pc_lines.len());
        for line in pc_lines {
            let input = line.input();
            let func_idx = intern_str(input.function);
            let file_idx = input.file.map_or(NO_STRING, &mut intern_str);
            let (decl_file_idx, decl_line) = input
                .declared
                .map_or((NO_STRING, 0), |(file, line)| (intern_str(file), line));
            encoded_lines.push((
                func_idx,
                input.role,
                file_idx,
                input.line,
                input.column,
                decl_file_idx,
                decl_line,
            ));
        }
        entries.push((pc.get(), encoded_lines));
    }

    let mut payload = Vec::new();
    payload.extend_from_slice(
        &u32::try_from(strings.len())
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    for s in &strings {
        payload.extend_from_slice(&u32::try_from(s.len()).unwrap_or(u32::MAX).to_le_bytes());
        payload.extend_from_slice(s.as_bytes());
    }
    payload.extend_from_slice(
        &u32::try_from(entries.len())
            .unwrap_or(u32::MAX)
            .to_le_bytes(),
    );
    for (pc, pc_lines) in entries {
        payload.extend_from_slice(&pc.to_le_bytes());
        payload.extend_from_slice(
            &u32::try_from(pc_lines.len())
                .unwrap_or(u32::MAX)
                .to_le_bytes(),
        );
        for (func_idx, role, file_idx, line, column, decl_file_idx, decl_line) in pc_lines {
            payload.extend_from_slice(&func_idx.to_le_bytes());
            payload.push(role);
            payload.extend_from_slice(&file_idx.to_le_bytes());
            payload.extend_from_slice(&line.to_le_bytes());
            payload.extend_from_slice(&column.to_le_bytes());
            payload.extend_from_slice(&decl_file_idx.to_le_bytes());
            payload.extend_from_slice(&decl_line.to_le_bytes());
        }
    }

    let checksum = twox_hash::XxHash3_128::oneshot(&payload).to_le_bytes();
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&checksum);
    out.extend_from_slice(&payload);
    out
}

struct Cursor<'a> {
    bytes: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.bytes.split_at_checked(n)?;
        self.bytes = tail;
        Some(head)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(*self.take(1)?.first()?)
    }

    fn u32(&mut self) -> Option<u32> {
        let chunk: [u8; 4] = self.take(4)?.try_into().ok()?;
        Some(u32::from_le_bytes(chunk))
    }

    fn u64(&mut self) -> Option<u64> {
        let chunk: [u8; 8] = self.take(8)?.try_into().ok()?;
        Some(u64::from_le_bytes(chunk))
    }
}

fn decode_symbols(bytes: &[u8]) -> Option<BTreeMap<ImageAddress, Vec<OwnedLine>>> {
    if bytes.len() < HEADER_LEN {
        return None;
    }
    let (header, payload) = bytes.split_at_checked(HEADER_LEN)?;
    if header.get(..8)? != MAGIC {
        return None;
    }
    let expected = header.get(8..24)?;
    let actual = twox_hash::XxHash3_128::oneshot(payload).to_le_bytes();
    if actual.as_slice() != expected {
        return None;
    }

    let mut cur = Cursor { bytes: payload };
    let string_count = usize::try_from(cur.u32()?).ok()?;
    if string_count > MAX_STRINGS {
        return None;
    }
    let mut strings: Vec<Arc<str>> = Vec::with_capacity(string_count);
    for _ in 0..string_count {
        let len = usize::try_from(cur.u32()?).ok()?;
        let raw = cur.take(len)?;
        let text = std::str::from_utf8(raw).ok()?;
        strings.push(Arc::from(text));
    }

    let entry_count = usize::try_from(cur.u32()?).ok()?;
    if entry_count > MAX_CACHED_PCS {
        return None;
    }
    let mut map = BTreeMap::new();
    for _ in 0..entry_count {
        let pc = ImageAddress::new(cur.u64()?);
        let line_count = usize::try_from(cur.u32()?).ok()?;
        if line_count > 1024 {
            return None;
        }
        let mut pc_lines = Vec::with_capacity(line_count);
        for _ in 0..line_count {
            let func_idx = usize::try_from(cur.u32()?).ok()?;
            let function = Arc::clone(strings.get(func_idx)?);
            let role_byte = cur.u8()?;
            let role = role_of(role_byte)?;
            let file_idx = cur.u32()?;
            let file = if file_idx == NO_STRING {
                None
            } else {
                Some(strings.get(usize::try_from(file_idx).ok()?)?.to_string())
            };
            let line = cur.u32()?;
            let column = cur.u32()?;
            let decl_file_idx = cur.u32()?;
            let decl_line = cur.u32()?;
            let declared = if decl_file_idx == NO_STRING {
                None
            } else {
                Some((
                    strings
                        .get(usize::try_from(decl_file_idx).ok()?)?
                        .to_string(),
                    decl_line,
                ))
            };
            pc_lines.push(OwnedLine::new(function, role, file, line, column, declared));
        }
        map.insert(pc, pc_lines);
    }

    if !cur.bytes.is_empty() {
        return None;
    }
    Some(map)
}
