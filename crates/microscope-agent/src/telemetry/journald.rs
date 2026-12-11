//! Direct binary systemd `.journal` file reader (no `libsystemd`, no `journalctl`).
//!
//! Supports uncompressed, `zstd`, and `lz4` (`lz4_flex`) data objects, atomic
//! cursor persistence in `<state_dir>/journal_cursor`, `systemd-coredump` crash
//! event extraction, and safe drop-counting on unsupported `XZ` or corrupt objects.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use super::normalizer::{RawLog, RawSenderContext, TelemetryEvent, TelemetryStats};

const JOURNAL_MAGIC: &[u8; 8] = b"LPKSHHRH";
const HEADER_MIN_SIZE: usize = 208;
const OBJECT_HEADER_SIZE: usize = 16;

// Object types in systemd journal binary format.
const OBJECT_DATA: u8 = 1;
const OBJECT_ENTRY: u8 = 3;

// Object compression flags.
const OBJECT_COMPRESSED_XZ: u8 = 1;
const OBJECT_COMPRESSED_LZ4: u8 = 2;
const OBJECT_COMPRESSED_ZSTD: u8 = 4;

// Data object payload offset (after 16B object header + 48B data metadata = 64B).
const DATA_PAYLOAD_OFFSET: usize = 64;
// Entry object header size (16B object header + 48B entry metadata = 64B).
const ENTRY_ITEMS_OFFSET: usize = 64;

const MAX_DECOMPRESSED_DATA_BYTES: usize = 256 * 1024;
/// Well-known `systemd-coredump` message ID.
pub const COREDUMP_MESSAGE_ID: &str = "fc2e22bc6ee647b6b90729ab34a250b1";

/// Persisted cursor tracking last read `(seqnum, realtime_usec)` across journal files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JournalCursor {
    pub seqnum: u64,
    pub realtime_usec: u64,
}

impl JournalCursor {
    #[must_use]
    pub fn load(path: &Path) -> Self {
        let Ok(text) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut parts = text.trim().split(':');
        let seqnum = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let realtime_usec = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        Self {
            seqnum,
            realtime_usec,
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("tmp");
        {
            let mut f = File::create(&tmp)?;
            writeln!(f, "{}:{}", self.seqnum, self.realtime_usec)?;
            f.sync_all()?;
        }
        fs::rename(&tmp, path)?;
        Ok(())
    }
}

/// Decoded single journal entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournalEntry {
    pub seqnum: u64,
    pub realtime_usec: u64,
    pub fields: BTreeMap<String, String>,
}

/// Reads entries from a binary `.journal` byte slice whose `(seqnum, realtime_usec)`
/// are strictly newer than `cursor`, updating `cursor` and recording any `XZ` or
/// corrupt-object drops in `stats`.
#[allow(clippy::too_many_lines)]
pub fn read_journal_bytes(
    bytes: &[u8],
    cursor: &mut JournalCursor,
    stats: Option<&TelemetryStats>,
) -> Vec<JournalEntry> {
    if bytes.len() < HEADER_MIN_SIZE || &bytes[..8] != JOURNAL_MAGIC {
        return Vec::new();
    }
    let header_size = usize::try_from(u64_le(bytes, 88)).unwrap_or(0);
    if header_size < HEADER_MIN_SIZE || header_size > bytes.len() {
        return Vec::new();
    }
    let tail_object_offset = usize::try_from(u64_le(bytes, 144)).unwrap_or(bytes.len());
    let limit = tail_object_offset.min(bytes.len());

    // First pass: index Data objects (`offset -> payload`) and scan Entry objects.
    // Objects are 8-byte aligned starting at `header_size`.
    let mut entries = Vec::new();
    let mut off = align8(header_size);
    while off + OBJECT_HEADER_SIZE <= bytes.len() && off <= limit {
        let obj_type = bytes[off];
        let obj_size = usize::try_from(u64_le(bytes, off + 8)).unwrap_or(0);
        if obj_size < OBJECT_HEADER_SIZE || off.saturating_add(obj_size) > bytes.len() {
            if let Some(s) = stats {
                s.record_drop("journald", "corrupt_object", 1);
            }
            break;
        }
        if obj_type == OBJECT_ENTRY && obj_size >= ENTRY_ITEMS_OFFSET {
            let seqnum = u64_le(bytes, off + 16);
            let realtime_usec = u64_le(bytes, off + 24);
            let is_newer = (realtime_usec, seqnum) > (cursor.realtime_usec, cursor.seqnum);
            if is_newer {
                let mut fields = BTreeMap::new();
                // Entry items are pairs of (object_offset: u64, hash: u64) (16 bytes each)
                // starting at `off + 64`.
                let mut item_off = off + ENTRY_ITEMS_OFFSET;
                let entry_end = off + obj_size;
                while item_off + 16 <= entry_end {
                    let data_off = usize::try_from(u64_le(bytes, item_off)).unwrap_or(0);
                    item_off += 16;
                    if let Some(payload) = decode_data_object(bytes, data_off, stats)
                        && let Some((k, v)) = payload.split_once('=')
                    {
                        fields.insert(k.to_owned(), v.to_owned());
                    }
                }
                if !fields.is_empty() {
                    if (realtime_usec, seqnum) > (cursor.realtime_usec, cursor.seqnum) {
                        cursor.realtime_usec = realtime_usec;
                        cursor.seqnum = seqnum;
                    }
                    entries.push(JournalEntry {
                        seqnum,
                        realtime_usec,
                        fields,
                    });
                }
            }
        }
        let next = align8(off.saturating_add(obj_size));
        if next <= off {
            break;
        }
        off = next;
    }
    entries
}

fn decode_data_object(
    bytes: &[u8],
    data_off: usize,
    stats: Option<&TelemetryStats>,
) -> Option<String> {
    if data_off < HEADER_MIN_SIZE || data_off + DATA_PAYLOAD_OFFSET > bytes.len() {
        return None;
    }
    let obj_type = bytes[data_off];
    if obj_type != OBJECT_DATA {
        return None;
    }
    let flags = bytes[data_off + 1];
    let obj_size = usize::try_from(u64_le(bytes, data_off + 8)).ok()?;
    if obj_size < DATA_PAYLOAD_OFFSET || data_off.saturating_add(obj_size) > bytes.len() {
        if let Some(s) = stats {
            s.record_drop("journald", "corrupt_object", 1);
        }
        return None;
    }
    let payload = &bytes[data_off + DATA_PAYLOAD_OFFSET..data_off + obj_size];

    let raw = if (flags & OBJECT_COMPRESSED_ZSTD) != 0 {
        let Ok(dec) = zstd::bulk::decompress(payload, MAX_DECOMPRESSED_DATA_BYTES) else {
            if let Some(s) = stats {
                s.record_drop("journald", "corrupt_zstd", 1);
            }
            return None;
        };
        dec
    } else if (flags & OBJECT_COMPRESSED_LZ4) != 0 {
        // systemd LZ4 journal objects prefix payload with 8-byte little-endian uncompressed size.
        if payload.len() < 8 {
            if let Some(s) = stats {
                s.record_drop("journald", "corrupt_lz4", 1);
            }
            return None;
        }
        let uncomp_len = usize::try_from(u64_le(payload, 0)).unwrap_or(usize::MAX);
        if uncomp_len > MAX_DECOMPRESSED_DATA_BYTES {
            if let Some(s) = stats {
                s.record_drop("journald", "lz4_too_large", 1);
            }
            return None;
        }
        let Ok(dec) = lz4_flex::block::decompress(&payload[8..], uncomp_len) else {
            if let Some(s) = stats {
                s.record_drop("journald", "corrupt_lz4", 1);
            }
            return None;
        };
        dec
    } else if (flags & OBJECT_COMPRESSED_XZ) != 0 {
        if let Some(s) = stats {
            s.record_drop("journald", "unsupported_xz", 1);
        }
        return None;
    } else {
        payload.to_vec()
    };

    Some(String::from_utf8_lossy(&raw).into_owned())
}

/// Converts a decoded `JournalEntry` into a `TelemetryEvent::Log` (extracting
/// `systemd-coredump` crash events automatically).
#[must_use]
pub fn journal_entry_to_event(
    entry: &JournalEntry,
    default_project: Option<&str>,
) -> TelemetryEvent {
    let ts_ns = i64::try_from(entry.realtime_usec)
        .unwrap_or(0)
        .saturating_mul(1_000);
    let prio = entry
        .fields
        .get("PRIORITY")
        .and_then(|s| s.parse::<u8>().ok())
        .unwrap_or(6);
    let (severity, severity_text) = syslog_priority_to_otel(prio);
    let unit = entry
        .fields
        .get("_SYSTEMD_UNIT")
        .or_else(|| entry.fields.get("SYSLOG_IDENTIFIER"))
        .cloned()
        .unwrap_or_default();
    let pid = entry
        .fields
        .get("COREDUMP_PID")
        .or_else(|| entry.fields.get("_PID"))
        .and_then(|s| s.parse::<u32>().ok());
    let body = entry.fields.get("MESSAGE").cloned().unwrap_or_default();

    let is_coredump =
        entry.fields.get("MESSAGE_ID").map(String::as_str) == Some(COREDUMP_MESSAGE_ID);
    let event = if is_coredump {
        "crash".to_owned()
    } else {
        String::new()
    };

    let mut attrs = BTreeMap::new();
    if !unit.is_empty() {
        attrs.insert("systemd.unit".to_owned(), unit.clone());
    }
    if is_coredump {
        for (k, attr_k) in [
            ("COREDUMP_SIGNAL", "crash.signal"),
            ("COREDUMP_SIGNAL_NAME", "crash.signal_name"),
            ("COREDUMP_EXE", "crash.exe"),
            ("COREDUMP_FILENAME", "crash.core_file"),
            ("COREDUMP_COMM", "crash.comm"),
        ] {
            if let Some(v) = entry.fields.get(k) {
                attrs.insert(attr_k.to_owned(), v.clone());
            }
        }
    }

    let process = entry
        .fields
        .get("COREDUMP_COMM")
        .or_else(|| entry.fields.get("_COMM"))
        .cloned()
        .unwrap_or_default();
    let sender = RawSenderContext {
        project: default_project.map(str::to_owned),
        service: if unit.is_empty() {
            process.clone()
        } else {
            unit
        },
        process,
        pid,
        ..RawSenderContext::default()
    };

    TelemetryEvent::Log(RawLog {
        ts_ns,
        observed_ts_ns: ts_ns,
        trace_id: [0; 16],
        span_id: 0,
        severity: if is_coredump { 21 } else { severity },
        severity_text: if is_coredump {
            "FATAL".to_owned()
        } else {
            severity_text.to_owned()
        },
        event,
        body,
        scope: "journald".to_owned(),
        attrs,
        sender,
    })
}

/// Discovers `.journal` files under configured directories (e.g. `/var/log/journal`).
#[must_use]
pub fn discover_journal_files(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for dir in dirs {
        collect_journals_recursive(dir, 0, &mut out);
    }
    out.sort();
    out
}

fn collect_journals_recursive(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 3 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_journals_recursive(&path, depth + 1, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some("journal") {
            out.push(path);
        }
    }
}

/// Maps syslog priority (`0..=7`) to `(otel_severity_number, text)`.
#[must_use]
pub const fn syslog_priority_to_otel(prio: u8) -> (u8, &'static str) {
    match prio {
        0..=2 => (21, "FATAL"),
        3 => (17, "ERROR"),
        4 => (13, "WARN"),
        5 | 6 => (9, "INFO"),
        _ => (5, "DEBUG"),
    }
}

const fn align8(n: usize) -> usize {
    (n + 7) & !7
}

fn u64_le(bytes: &[u8], off: usize) -> u64 {
    bytes
        .get(off..off + 8)
        .and_then(|s| s.try_into().ok())
        .map_or(0, u64::from_le_bytes)
}

/// Fuzz entry point for binary `.journal` file decoding.
pub fn fuzz_journal_file(data: &[u8]) {
    let mut cursor = JournalCursor::default();
    let _ = read_journal_bytes(data, &mut cursor, None);
}

#[cfg(test)]
mod tests {
    use super::*;

    type SyntheticEntry<'a> = (u64, u64, Vec<(&'a str, u8)>);

    /// Builds a valid synthetic systemd binary `.journal` buffer with selectable
    /// compression per data object (0=none, 1=xz, 2=lz4, 4=zstd).
    fn build_synthetic_journal(entries: &[SyntheticEntry<'_>]) -> Vec<u8> {
        let header_size = 240_usize;
        let mut buf = vec![0_u8; header_size];
        buf[..8].copy_from_slice(JOURNAL_MAGIC);
        buf[88..96].copy_from_slice(&(header_size as u64).to_le_bytes());

        let mut last_off = 0_usize;
        for (seqnum, rt_usec, kvs) in entries {
            let mut data_offs = Vec::new();
            for (kv, comp_flag) in kvs {
                let off = align8(buf.len());
                buf.resize(off, 0);
                let payload = match *comp_flag {
                    OBJECT_COMPRESSED_ZSTD => zstd::bulk::compress(kv.as_bytes(), 1).unwrap(),
                    OBJECT_COMPRESSED_LZ4 => {
                        let mut p = (kv.len() as u64).to_le_bytes().to_vec();
                        p.extend_from_slice(&lz4_flex::block::compress(kv.as_bytes()));
                        p
                    }
                    _ => kv.as_bytes().to_vec(),
                };
                let size = DATA_PAYLOAD_OFFSET + payload.len();
                let mut hdr = vec![0_u8; DATA_PAYLOAD_OFFSET];
                hdr[0] = OBJECT_DATA;
                hdr[1] = *comp_flag;
                hdr[8..16].copy_from_slice(&(size as u64).to_le_bytes());
                buf.extend_from_slice(&hdr);
                buf.extend_from_slice(&payload);
                data_offs.push(off as u64);
            }

            let entry_off = align8(buf.len());
            buf.resize(entry_off, 0);
            last_off = entry_off;
            let entry_size = ENTRY_ITEMS_OFFSET + data_offs.len() * 16;
            let mut ehdr = vec![0_u8; ENTRY_ITEMS_OFFSET];
            ehdr[0] = OBJECT_ENTRY;
            ehdr[8..16].copy_from_slice(&(entry_size as u64).to_le_bytes());
            ehdr[16..24].copy_from_slice(&seqnum.to_le_bytes());
            ehdr[24..32].copy_from_slice(&rt_usec.to_le_bytes());
            buf.extend_from_slice(&ehdr);
            for doff in data_offs {
                buf.extend_from_slice(&doff.to_le_bytes());
                buf.extend_from_slice(&0_u64.to_le_bytes());
            }
        }
        buf[144..152].copy_from_slice(&(last_off as u64).to_le_bytes());
        buf
    }

    #[test]
    fn reads_uncompressed_zstd_lz4_counts_xz_and_extracts_coredump_crash() {
        let journal = build_synthetic_journal(&[
            (
                1,
                1_700_000_000_000_000,
                vec![
                    ("_SYSTEMD_UNIT=nginx.service", 0),
                    ("PRIORITY=3", OBJECT_COMPRESSED_LZ4),
                    ("MESSAGE=worker died", OBJECT_COMPRESSED_ZSTD),
                    ("UNSUPPORTED=skip", OBJECT_COMPRESSED_XZ),
                ],
            ),
            (
                2,
                1_700_000_001_000_000,
                vec![
                    ("MESSAGE_ID=fc2e22bc6ee647b6b90729ab34a250b1", 0),
                    ("COREDUMP_PID=4242", OBJECT_COMPRESSED_ZSTD),
                    ("COREDUMP_SIGNAL_NAME=SIGSEGV", OBJECT_COMPRESSED_LZ4),
                    ("COREDUMP_EXE=/usr/bin/api", 0),
                    ("COREDUMP_COMM=api", 0),
                    (
                        "COREDUMP_FILENAME=/var/lib/systemd/coredump/core.api.zst",
                        0,
                    ),
                    ("MESSAGE=Process 4242 (api) dumped core.", 0),
                ],
            ),
        ]);

        let stats = TelemetryStats::default();
        let mut cursor = JournalCursor::default();
        let entries = read_journal_bytes(&journal, &mut cursor, Some(&stats));
        assert_eq!(entries.len(), 2);
        assert_eq!(stats.drops_for("journald", "unsupported_xz"), 1);

        let ev1 = journal_entry_to_event(&entries[0], Some("infra"));
        match ev1 {
            TelemetryEvent::Log(l) => {
                assert_eq!(l.severity, 17);
                assert_eq!(l.body, "worker died");
                assert_eq!(l.sender.service, "nginx.service");
                assert!(l.event.is_empty());
            }
            _ => panic!("expected log"),
        }

        let ev2 = journal_entry_to_event(&entries[1], Some("infra"));
        match ev2 {
            TelemetryEvent::Log(l) => {
                assert_eq!(l.event, "crash");
                assert_eq!(l.severity, 21);
                assert_eq!(l.sender.pid, Some(4242));
                assert_eq!(
                    l.attrs.get("crash.signal_name").map(String::as_str),
                    Some("SIGSEGV")
                );
                assert_eq!(
                    l.attrs.get("crash.exe").map(String::as_str),
                    Some("/usr/bin/api")
                );
            }
            _ => panic!("expected crash log"),
        }

        // Cursor persistence & resume reads zero duplicates!
        let scratch = crate::scratch::Scratch::new();
        let cpath = scratch.path().join("journal_cursor");
        cursor.save(&cpath).unwrap();
        let mut reloaded = JournalCursor::load(&cpath);
        let again = read_journal_bytes(&journal, &mut reloaded, Some(&stats));
        assert!(again.is_empty());
    }
}
