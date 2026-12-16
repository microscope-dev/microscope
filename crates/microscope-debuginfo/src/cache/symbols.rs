//! Compact on-disk cache mapping non-overlapping address intervals `[start, end)`
//! to symbolized [`OwnedLine`] lists.
//!
//! Used by demand-driven DWARF symbolication so repeated `record` and
//! `report --disassemble` runs against an unchanged binary hit the cache even
//! when samples land on different instructions within previously symbolized
//! functions.

use std::io::Write as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use foldhash::HashMap;

use super::{ImageCache, Key, TEMPORARY, WRITES, WriteError, report};
use crate::profiler::OwnedLine;
use microscope_core::ImageAddress;
use microscope_data::capture::records::role_of;

pub(super) const SYMBOLS_SUFFIX: &str = ".symbols";

const MAGIC: &[u8; 8] = b"MSYM\0\0\0\x02";
const HEADER_LEN: usize = 8 + 16;
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_STRINGS: usize = 512 * 1024;
pub const MAX_CACHED_INTERVALS: usize = 65_536;
const NO_STRING: u32 = u32::MAX;

/// Half-open symbolized address interval `[start, end)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedInterval {
    pub start: u64,
    pub end: u64,
    pub lines: Vec<OwnedLine>,
}

/// Sorted, non-overlapping table of symbolized address intervals for one module.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SymbolCacheData {
    pub intervals: Vec<CachedInterval>,
}

impl SymbolCacheData {
    #[must_use]
    pub fn get(&self, pc: ImageAddress) -> Option<&[OwnedLine]> {
        let addr = pc.get();
        let idx = self.intervals.partition_point(|iv| iv.start <= addr);
        let iv = self.intervals.get(idx.checked_sub(1)?)?;
        (addr < iv.end).then_some(iv.lines.as_slice())
    }
}

impl ImageCache {
    fn symbols_path(&self, key: Key) -> PathBuf {
        self.directory.join(format!("{key}{SYMBOLS_SUFFIX}"))
    }

    /// Reads cached symbolized address intervals for `key`, discarding corrupt files.
    #[must_use]
    pub fn get_symbols(&self, key: Key) -> Option<SymbolCacheData> {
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

    /// Atomically writes cached symbolized intervals for `key`, evicting older
    /// cache entries as needed to stay within cache capacity.
    pub fn put_symbols(&self, key: Key, data: &SymbolCacheData) -> Result<(), WriteError> {
        let failed = |error| WriteError {
            key,
            directory: self.directory.clone(),
            error,
        };

        let encoded = encode_symbols(data);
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

/// Normalizes a raw list of intervals into sorted, non-overlapping, coalesced intervals
/// (later entries win on overlap when sorted by start, keeping longer/more specific clean).
#[expect(
    clippy::suspicious_operation_groupings,
    reason = "adjacent half-open intervals coalesce when last.end == next.start"
)]
fn normalize_fresh(mut fresh: Vec<CachedInterval>) -> Vec<CachedInterval> {
    fresh.retain(|iv| iv.start < iv.end);
    fresh.sort_by_key(|iv| (iv.start, std::cmp::Reverse(iv.end)));
    let mut out: Vec<CachedInterval> = Vec::with_capacity(fresh.len());
    for iv in fresh {
        if let Some(last) = out.last_mut() {
            if iv.start < last.end {
                if iv.end <= last.end {
                    continue;
                }
                let trimmed = CachedInterval {
                    start: last.end,
                    end: iv.end,
                    lines: iv.lines,
                };
                if trimmed.start < trimmed.end {
                    if last.end == trimmed.start && last.lines == trimmed.lines {
                        last.end = trimmed.end;
                    } else {
                        out.push(trimmed);
                    }
                }
                continue;
            }
            if last.end == iv.start && last.lines == iv.lines {
                last.end = iv.end;
                continue;
            }
        }
        out.push(iv);
    }
    out
}

/// Merges `fresh` into `existing` (fresh takes precedence on overlap), coalesces
/// adjacent intervals with identical lines, and caps the result to
/// [`MAX_CACHED_INTERVALS`], retaining fresh intervals first.
#[must_use]
pub fn merge_capped(existing: SymbolCacheData, fresh: Vec<CachedInterval>) -> SymbolCacheData {
    let fresh = normalize_fresh(fresh);
    if fresh.is_empty() {
        return existing;
    }
    if fresh.len() >= MAX_CACHED_INTERVALS {
        return SymbolCacheData {
            intervals: fresh.into_iter().take(MAX_CACHED_INTERVALS).collect(),
        };
    }

    // Subtract fresh intervals from existing intervals so combined pieces never overlap.
    let mut kept_existing: Vec<CachedInterval> = Vec::with_capacity(existing.intervals.len());
    let mut fi = 0usize;
    for mut old in existing.intervals {
        while fi < fresh.len() && fresh.get(fi).is_some_and(|f| f.end <= old.start) {
            fi += 1;
        }
        let mut scan = fi;
        while old.start < old.end {
            let Some(f) = fresh.get(scan) else {
                kept_existing.push(old);
                break;
            };
            if f.start >= old.end {
                kept_existing.push(old);
                break;
            }
            if f.start > old.start {
                kept_existing.push(CachedInterval {
                    start: old.start,
                    end: f.start,
                    lines: old.lines.clone(),
                });
            }
            old.start = f.end;
            scan += 1;
        }
    }

    let room = MAX_CACHED_INTERVALS.saturating_sub(fresh.len());
    if kept_existing.len() > room {
        let drop_count = kept_existing.len() - room;
        kept_existing.drain(..drop_count);
    }

    let mut combined = Vec::with_capacity(kept_existing.len() + fresh.len());
    combined.extend(kept_existing);
    combined.extend(fresh);
    combined.sort_by_key(|iv| iv.start);

    let mut coalesced: Vec<CachedInterval> = Vec::with_capacity(combined.len());
    for iv in combined {
        if let Some(last) = coalesced.last_mut()
            && last.end == iv.start
            && last.lines == iv.lines
        {
            last.end = iv.end;
            continue;
        }
        coalesced.push(iv);
    }

    SymbolCacheData {
        intervals: coalesced,
    }
}

fn encode_symbols<'a>(data: &'a SymbolCacheData) -> Vec<u8> {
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

    let mut entries = Vec::with_capacity(data.intervals.len().min(MAX_CACHED_INTERVALS));
    for iv in data.intervals.iter().take(MAX_CACHED_INTERVALS) {
        let mut encoded_lines = Vec::with_capacity(iv.lines.len());
        for line in &iv.lines {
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
        entries.push((iv.start, iv.end, encoded_lines));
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
    for (start, end, pc_lines) in entries {
        payload.extend_from_slice(&start.to_le_bytes());
        payload.extend_from_slice(&end.to_le_bytes());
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

fn decode_symbols(bytes: &[u8]) -> Option<SymbolCacheData> {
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
    if entry_count > MAX_CACHED_INTERVALS {
        return None;
    }
    let mut intervals = Vec::with_capacity(entry_count);
    let mut prev_end = 0u64;
    for idx in 0..entry_count {
        let start = cur.u64()?;
        let end = cur.u64()?;
        if start >= end || (idx > 0 && start < prev_end) {
            return None;
        }
        prev_end = end;
        let line_count = usize::try_from(cur.u32()?).ok()?;
        if line_count > 1024 {
            return None;
        }
        let mut lines = Vec::with_capacity(line_count);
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
            lines.push(OwnedLine::new(function, role, file, line, column, declared));
        }
        intervals.push(CachedInterval { start, end, lines });
    }

    if !cur.bytes.is_empty() {
        return None;
    }
    Some(SymbolCacheData { intervals })
}
