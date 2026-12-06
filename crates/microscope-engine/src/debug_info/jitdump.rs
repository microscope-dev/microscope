//! Incremental parser for Linux `perf` `jitdump` (`jit-*.dump`) files.
//!
//! Supports the standard `JiTD` binary format emitted by `JavaScriptCore` / Bun
//! (`BUN_JSC_useJITDump=1`), V8 (`--perf-prof`), JVM (`libperfjvmti`), `PyPy`,
//! Wasmtime, and other JIT runtimes.

use std::sync::Arc;

use super::perf_map::{Entry, Jitted};

const MAGIC_LE: u32 = 0x4A69_5444; // "DTiJ" in little-endian
const MAGIC_BE: u32 = 0x4454_694A;
const MIN_HEADER_SIZE: usize = 40;
const MAX_HEADER_SIZE: usize = 4096;
const RECORD_HEADER_SIZE: usize = 16;
const MAX_RECORD_SIZE: usize = 4 * 1024 * 1024;
const MAX_SYMBOL_SIZE: u64 = 16 * 1024 * 1024;
const MAX_CODE_BYTES: usize = 64 * 1024;
const MAX_DEBUG_ENTRIES: usize = 16_384;

const RECORD_CODE_LOAD: u32 = 0;
const RECORD_CODE_MOVE: u32 = 1;
const RECORD_CODE_DEBUG_INFO: u32 = 2;

/// Parsed `jitdump` file header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub big_endian: bool,
    pub version: u32,
    pub size: usize,
    pub pid: u32,
}

/// Source-line mapping emitted by `JIT_CODE_DEBUG_INFO`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugLine {
    pub address: u64,
    pub line: u32,
    pub file: Arc<str>,
}

/// Decoded event from a `jitdump` stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Load(Jitted),
    Move {
        old_start: u64,
        new_start: u64,
        size: u64,
    },
    DebugInfo {
        code_addr: u64,
        lines: Vec<DebugLine>,
    },
}

/// Outcome of parsing a `jitdump` header from the start of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderParse {
    /// Not enough bytes written yet to parse the complete header.
    Incomplete,
    /// Valid header parsed; records begin at `header.header_size`.
    Parsed(Header),
    /// Invalid magic, version, or header size.
    Invalid,
}

/// Returns true if a mapped file path looks like a Linux `perf` jitdump file
/// (e.g. `/tmp/jit-1234.dump` or Bun/JSC's `/tmp/jit-1235-1234.dump`).
#[must_use]
pub fn is_jitdump_path(path: &[u8]) -> bool {
    let base = path.rsplit(|&byte| byte == b'/').next().unwrap_or(path);
    base.starts_with(b"jit-") && base.ends_with(b".dump") && base.len() > 9
}

fn read_u32(bytes: &[u8], offset: usize, big_endian: bool) -> Option<u32> {
    let slice: [u8; 4] = bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?;
    Some(if big_endian {
        u32::from_be_bytes(slice)
    } else {
        u32::from_le_bytes(slice)
    })
}

fn read_u64(bytes: &[u8], offset: usize, big_endian: bool) -> Option<u64> {
    let slice: [u8; 8] = bytes.get(offset..offset.checked_add(8)?)?.try_into().ok()?;
    Some(if big_endian {
        u64::from_be_bytes(slice)
    } else {
        u64::from_le_bytes(slice)
    })
}

/// Parses the 40-byte `jitdump` header at the start of `bytes`.
#[must_use]
pub fn parse_header(bytes: &[u8]) -> HeaderParse {
    if bytes.len() < MIN_HEADER_SIZE {
        return HeaderParse::Incomplete;
    }
    let Some(magic_le) = read_u32(bytes, 0, false) else {
        return HeaderParse::Invalid;
    };
    let big_endian = match magic_le {
        MAGIC_LE => false,
        MAGIC_BE => true,
        _ => return HeaderParse::Invalid,
    };
    let (Some(version), Some(total_size), Some(pid)) = (
        read_u32(bytes, 4, big_endian),
        read_u32(bytes, 8, big_endian),
        read_u32(bytes, 20, big_endian),
    ) else {
        return HeaderParse::Invalid;
    };
    let Ok(header_size) = usize::try_from(total_size) else {
        return HeaderParse::Invalid;
    };
    if version == 0 || !(MIN_HEADER_SIZE..=MAX_HEADER_SIZE).contains(&header_size) {
        return HeaderParse::Invalid;
    }
    if bytes.len() < header_size {
        return HeaderParse::Incomplete;
    }
    HeaderParse::Parsed(Header {
        big_endian,
        version,
        size: header_size,
        pid,
    })
}

/// Incrementally parses complete `jitdump` records from `bytes` (starting at a
/// record boundary) and returns `(events, bytes_consumed, corrupt)`.
///
/// Any partial trailing record is left unconsumed so a subsequent read after
/// the JIT finishes flushing can parse it cleanly.
#[must_use]
pub fn parse_records(bytes: &[u8], header: Header) -> (Vec<Event>, usize, bool) {
    let mut events = Vec::new();
    let mut offset = 0_usize;
    let be = header.big_endian;

    while let Some(rem) = bytes.get(offset..) {
        if rem.len() < RECORD_HEADER_SIZE {
            break;
        }
        let (Some(id), Some(total_size)) = (read_u32(rem, 0, be), read_u32(rem, 4, be)) else {
            break;
        };
        let Ok(record_len) = usize::try_from(total_size) else {
            return (events, offset, true);
        };
        if !(RECORD_HEADER_SIZE..=MAX_RECORD_SIZE).contains(&record_len) {
            return (events, offset, true);
        }
        let Some(record) = rem.get(..record_len) else {
            // Incomplete trailing record: retry on next read.
            break;
        };

        match id {
            RECORD_CODE_LOAD => {
                if let Some(jitted) = parse_code_load(record, be) {
                    events.push(Event::Load(jitted));
                }
            }
            RECORD_CODE_MOVE => {
                if let Some(moved) = parse_code_move(record, be) {
                    events.push(moved);
                }
            }
            RECORD_CODE_DEBUG_INFO => {
                if let Some(debug) = parse_debug_info(record, be) {
                    events.push(debug);
                }
            }
            _ => {}
        }

        offset += record_len;
    }

    (events, offset, false)
}

fn parse_code_load(record: &[u8], be: bool) -> Option<Jitted> {
    // 16B record header + pid(4) + tid(4) + vma(8) + code_addr(8) + code_size(8) + code_index(8) = 56B
    let code_addr = read_u64(record, 32, be)?;
    let code_size = read_u64(record, 40, be)?;
    if code_size == 0 || code_size > MAX_SYMBOL_SIZE {
        return None;
    }
    let end = code_addr
        .checked_add(code_size)
        .filter(|&end| end > code_addr)?;

    let tail = record.get(56..)?;
    let nul = tail.iter().position(|&byte| byte == 0)?;
    let name_bytes = tail.get(..nul)?;
    let name: Arc<str> = String::from_utf8_lossy(name_bytes).into();
    if name.is_empty() {
        return None;
    }

    let code_start = nul + 1;
    let code_len = usize::try_from(code_size).ok();
    let code = code_len
        .filter(|&len| len > 0 && len <= MAX_CODE_BYTES)
        .and_then(|len| tail.get(code_start..code_start.checked_add(len)?))
        .map(Arc::from);

    Some(Jitted {
        entry: Entry {
            start: code_addr,
            end,
            name,
        },
        code,
    })
}

fn parse_code_move(record: &[u8], be: bool) -> Option<Event> {
    // 16B header + pid(4) + tid(4) + vma(8) + old_code_addr(8) + new_code_addr(8) + code_size(8) + code_index(8) = 64B
    let old_start = read_u64(record, 32, be)?;
    let new_start = read_u64(record, 40, be)?;
    let size = read_u64(record, 48, be)?;
    if size == 0 || size > MAX_SYMBOL_SIZE {
        return None;
    }
    let _ = new_start.checked_add(size).filter(|&end| end > new_start)?;
    Some(Event::Move {
        old_start,
        new_start,
        size,
    })
}

fn parse_debug_info(record: &[u8], be: bool) -> Option<Event> {
    let code_addr = read_u64(record, 16, be)?;
    let nr_entry = usize::try_from(read_u64(record, 24, be)?).ok()?;
    let count = nr_entry.min(MAX_DEBUG_ENTRIES);
    let mut lines = Vec::with_capacity(count.min(256));
    let mut cursor = 32_usize;

    let mut prev_file: Option<Arc<str>> = None;

    for _ in 0..count {
        let Some(addr) = read_u64(record, cursor, be) else {
            break;
        };
        let Some(line) = cursor
            .checked_add(8)
            .and_then(|off| read_u32(record, off, be))
        else {
            break;
        };
        let Some(name_start) = cursor.checked_add(16) else {
            break;
        };
        let Some(tail) = record.get(name_start..) else {
            break;
        };
        let Some(nul) = tail.iter().position(|&byte| byte == 0) else {
            break;
        };
        let raw_name = tail.get(..nul)?;
        let file = if raw_name == [0xff] {
            prev_file.clone()
        } else if raw_name.is_empty() {
            None
        } else {
            let parsed: Arc<str> = String::from_utf8_lossy(raw_name).into();
            prev_file = Some(Arc::clone(&parsed));
            Some(parsed)
        };
        cursor = name_start.checked_add(nul)?.checked_add(1)?;
        if let Some(file) = file
            && line > 0
        {
            lines.push(DebugLine {
                address: addr,
                line,
                file,
            });
        }
    }

    (!lines.is_empty()).then_some(Event::DebugInfo { code_addr, lines })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_header(pid: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(40);
        out.extend_from_slice(&MAGIC_LE.to_le_bytes());
        out.extend_from_slice(&1_u32.to_le_bytes());
        out.extend_from_slice(&40_u32.to_le_bytes());
        out.extend_from_slice(&62_u32.to_le_bytes()); // EM_X86_64
        out.extend_from_slice(&0_u32.to_le_bytes());
        out.extend_from_slice(&pid.to_le_bytes());
        out.extend_from_slice(&12345_u64.to_le_bytes());
        out.extend_from_slice(&0_u64.to_le_bytes());
        out
    }

    fn make_load(addr: u64, name: &str, code: &[u8]) -> Vec<u8> {
        let total = 56 + name.len() + 1 + code.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&RECORD_CODE_LOAD.to_le_bytes());
        out.extend_from_slice(&u32::try_from(total).expect("size").to_le_bytes());
        out.extend_from_slice(&100_u64.to_le_bytes());
        out.extend_from_slice(&42_u32.to_le_bytes());
        out.extend_from_slice(&42_u32.to_le_bytes());
        out.extend_from_slice(&addr.to_le_bytes());
        out.extend_from_slice(&addr.to_le_bytes());
        out.extend_from_slice(&(code.len() as u64).to_le_bytes());
        out.extend_from_slice(&1_u64.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        out.extend_from_slice(code);
        out
    }

    fn make_move(old_addr: u64, new_addr: u64, size: u64) -> Vec<u8> {
        let mut out = Vec::with_capacity(64);
        out.extend_from_slice(&RECORD_CODE_MOVE.to_le_bytes());
        out.extend_from_slice(&64_u32.to_le_bytes());
        out.extend_from_slice(&200_u64.to_le_bytes());
        out.extend_from_slice(&42_u32.to_le_bytes());
        out.extend_from_slice(&42_u32.to_le_bytes());
        out.extend_from_slice(&new_addr.to_le_bytes());
        out.extend_from_slice(&old_addr.to_le_bytes());
        out.extend_from_slice(&new_addr.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&1_u64.to_le_bytes());
        out
    }

    fn make_debug(code_addr: u64, entries: &[(u64, u32, &str)]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&code_addr.to_le_bytes());
        body.extend_from_slice(&(entries.len() as u64).to_le_bytes());
        for &(addr, line, file) in entries {
            body.extend_from_slice(&addr.to_le_bytes());
            body.extend_from_slice(&line.to_le_bytes());
            body.extend_from_slice(&0_u32.to_le_bytes());
            body.extend_from_slice(file.as_bytes());
            body.push(0);
        }
        let total = 16 + body.len();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&RECORD_CODE_DEBUG_INFO.to_le_bytes());
        out.extend_from_slice(&u32::try_from(total).expect("size").to_le_bytes());
        out.extend_from_slice(&300_u64.to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn recognizes_jitdump_paths() {
        assert!(is_jitdump_path(b"/tmp/jit-1234.dump"));
        assert!(is_jitdump_path(b"/tmp/dir/jit-252209-252203.dump"));
        assert!(!is_jitdump_path(b"/tmp/jit-.dump"));
        assert!(!is_jitdump_path(b"/tmp/perf-1234.map"));
        assert!(!is_jitdump_path(b"/usr/lib/libc.so.6"));
    }

    #[test]
    fn parses_header_load_move_debug_and_incremental_tail() {
        let mut data = make_header(42);
        let code = [0x55, 0x48, 0x89, 0xe5, 0x5d, 0xc3];
        let load = make_load(0x7f00_1000, "JSC-FTL: hotJs#By760H", &code);
        let mv = make_move(0x7f00_1000, 0x7f00_2000, code.len() as u64);
        let dbg = make_debug(0x7f00_2000, &[(0x7f00_2000, 12, "app.js")]);
        data.extend_from_slice(&load);
        data.extend_from_slice(&mv);
        data.extend_from_slice(&dbg);

        assert_eq!(
            parse_header(data.get(..16).expect("prefix")),
            HeaderParse::Incomplete
        );
        let HeaderParse::Parsed(header) = parse_header(&data) else {
            panic!("expected valid header");
        };
        assert_eq!(header.pid, 42);
        assert_eq!(header.size, 40);

        // Truncated mid-way through the debug record should parse load + move only.
        let cut = data.len() - 5;
        let (events, consumed, corrupt) =
            parse_records(data.get(header.size..cut).expect("truncated slice"), header);
        assert!(!corrupt);
        assert_eq!(events.len(), 2);
        assert_eq!(consumed, load.len() + mv.len());

        // Resume from consumed offset once full bytes arrive.
        let (rest, consumed_rest, corrupt) =
            parse_records(data.get(header.size + consumed..).expect("tail"), header);
        assert!(!corrupt);
        assert_eq!(consumed_rest, dbg.len());
        assert_eq!(
            rest,
            vec![Event::DebugInfo {
                code_addr: 0x7f00_2000,
                lines: vec![DebugLine {
                    address: 0x7f00_2000,
                    line: 12,
                    file: "app.js".into(),
                }],
            }]
        );
    }

    #[test]
    fn rejects_zero_length_and_oversized_records_and_symbols() {
        let header = Header {
            big_endian: false,
            version: 1,
            size: 40,
            pid: 1,
        };
        let bad = [0_u8; 16];
        let (events, consumed, corrupt) = parse_records(&bad, header);
        assert!(events.is_empty());
        assert_eq!(consumed, 0);
        assert!(corrupt);

        // Record claiming > MAX_RECORD_SIZE must be marked corrupt, not waited on forever.
        let mut huge = [0_u8; 16];
        huge.get_mut(4..8)
            .expect("size field")
            .copy_from_slice(&(u32::try_from(MAX_RECORD_SIZE + 1).expect("u32")).to_le_bytes());
        let (events, consumed, corrupt) = parse_records(&huge, header);
        assert!(events.is_empty());
        assert_eq!(consumed, 0);
        assert!(corrupt);

        // Code load claiming 1 GiB code_size is ignored cleanly.
        let mut giant_load = make_load(0x1000, "giant", &[]);
        giant_load
            .get_mut(40..48)
            .expect("code_size field")
            .copy_from_slice(&(1_u64 << 30).to_le_bytes());
        let (events, consumed, corrupt) = parse_records(&giant_load, header);
        assert!(!corrupt);
        assert_eq!(consumed, giant_load.len());
        assert!(events.is_empty());
    }

    #[test]
    fn parses_big_endian_header_and_same_file_debug_marker() {
        let mut out = Vec::with_capacity(40);
        out.extend_from_slice(&MAGIC_BE.to_le_bytes());
        out.extend_from_slice(&1_u32.to_be_bytes());
        out.extend_from_slice(&40_u32.to_be_bytes());
        out.extend_from_slice(&62_u32.to_be_bytes());
        out.extend_from_slice(&0_u32.to_be_bytes());
        out.extend_from_slice(&77_u32.to_be_bytes());
        out.extend_from_slice(&0_u64.to_be_bytes());
        out.extend_from_slice(&0_u64.to_be_bytes());
        let HeaderParse::Parsed(header) = parse_header(&out) else {
            panic!("expected valid big-endian header");
        };
        assert!(header.big_endian);
        assert_eq!(header.pid, 77);

        let le_header = Header {
            big_endian: false,
            version: 1,
            size: 40,
            pid: 1,
        };
        let mut body = Vec::new();
        body.extend_from_slice(&0x2000_u64.to_le_bytes());
        body.extend_from_slice(&2_u64.to_le_bytes());
        // Entry 1: file "a.js" line 10
        body.extend_from_slice(&0x2000_u64.to_le_bytes());
        body.extend_from_slice(&10_u32.to_le_bytes());
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.extend_from_slice(b"a.js\0");
        // Entry 2: 0xff same-file marker, line 11
        body.extend_from_slice(&0x2008_u64.to_le_bytes());
        body.extend_from_slice(&11_u32.to_le_bytes());
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.extend_from_slice(&[0xff, 0]);
        let mut rec = Vec::new();
        rec.extend_from_slice(&RECORD_CODE_DEBUG_INFO.to_le_bytes());
        rec.extend_from_slice(&u32::try_from(16 + body.len()).expect("len").to_le_bytes());
        rec.extend_from_slice(&0_u64.to_le_bytes());
        rec.extend_from_slice(&body);
        let (events, _, corrupt) = parse_records(&rec, le_header);
        assert!(!corrupt);
        assert_eq!(
            events,
            vec![Event::DebugInfo {
                code_addr: 0x2000,
                lines: vec![
                    DebugLine {
                        address: 0x2000,
                        line: 10,
                        file: "a.js".into(),
                    },
                    DebugLine {
                        address: 0x2008,
                        line: 11,
                        file: "a.js".into(),
                    },
                ],
            }]
        );
    }
}
