//! OS-neutral Mach-O `MH_CORE` core-dump parser, Mach-O module verifier,
//! `DyldCache` fallback loader, and pure-Rust test core writer.
//!
//! Parses 64-bit little-endian arm64 Mach-O cores produced by `lldb process
//! save-core` and XNU kernel core dumps identically on Linux and macOS.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::sync::Arc;

use object::elf;
use object::macho;
use object::read::macho::{MachHeader as _, Segment as _};
use object::{LittleEndian, ReadRef};

use crate::TargetDescription;
use crate::arch::{FloatingRegisters, Registers, aarch64};
use crate::debug_info::macho::SliceRef;

use super::elf::{
    CoreDump, CoreError, CoreFileMapping, CoreMemory, CoreProcess, CoreSegment, CoreSignal,
    CoreThread, ImageMappings, ParsedCore, invalid,
};
pub(super) use super::macho_modules::resolve_macho_modules;
pub use super::macho_modules::{macho_uuid, macho_uuid_from_reader};

const ARM_THREAD_STATE64: u32 = 6;
const ARM_EXCEPTION_STATE64: u32 = 7;
const ARM_EXCEPTION_STATE64_V2: u32 = 10;
const ARM_NEON_STATE64: u32 = 17;
/// Extended thread state flavor: 4-byte `ARM_PAGEIN_STATE` is ignored, while
/// an 8-byte payload carries `TPIDRRO_EL0`.
const ARM_EXTENDED_TPIDRRO_FLAVOR: u32 = 27;

const ARM_THREAD_STATE64_BYTES: usize = 272;
const ARM_EXCEPTION_STATE64_BYTES: usize = 16;
const ARM_NEON_STATE64_MIN_BYTES: usize = 520;

const VM_PROT_READ: u32 = 1;
pub(super) const VM_PROT_WRITE: u32 = 2;
const VM_PROT_EXECUTE: u32 = 4;

/// Byte offset of `uint64_t thread_id` inside Darwin arm64 `struct _pthread`
/// (immediately preceding `tsd[0]` at `offset 0xe0`, where `TPIDRRO_EL0 & !7` points).
const PTHREAD_THREAD_ID_OFFSET: u64 = 0xd8;
const MAX_PTHREAD_HEADER_SPAN: u64 = 0x400;

const MAX_NOTE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CORE_IMAGES: usize = 16_384;
const MAX_IMAGE_SEGMENTS: usize = 1_024;
const MAX_PATH_BYTES: usize = 4_096;
const MAX_SCAN_PAGES: usize = 4_096;
const SCAN_STEP: u64 = 0x4000;
const MAX_IN_MEMORY_HEADER: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachoCoreImage {
    pub(crate) path: PathBuf,
    pub(crate) load_address: u64,
    pub(crate) uuid: Option<[u8; 16]>,
    pub(crate) segments: Vec<(String, u64)>,
    pub(crate) filetype: Option<u32>,
}

impl MachoCoreImage {
    pub(super) fn to_image_mappings(&self) -> ImageMappings {
        ImageMappings {
            path: self.path.clone(),
            mappings: vec![CoreFileMapping {
                start: self.load_address,
                end: self.load_address.saturating_add(1),
                file_offset: 0,
                path: self.path.clone(),
            }],
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ArmExceptionState {
    far: u64,
    esr: u64,
    exception: u32,
}

struct ParsedThread {
    regs: aarch64::Registers,
    neon: Option<aarch64::FloatingRegisters>,
    exception: Option<ArmExceptionState>,
    tpidrro: u64,
}

#[derive(Default)]
struct ProcessMetadataNote {
    pid: Option<u32>,
    name: Option<String>,
    arguments: Option<String>,
    signal: Option<i32>,
    threads: Vec<ThreadMetadataNote>,
}

#[derive(Default)]
struct ThreadMetadataNote {
    tid: Option<u64>,
    name: Option<String>,
    tpidrro: Option<u64>,
    crashed: bool,
    signal: Option<i32>,
}

pub fn parse<'data, R: ReadRef<'data>>(data: R, len: u64) -> Result<ParsedCore, CoreError> {
    let header = macho::MachHeader64::<LittleEndian>::parse(data, 0)
        .map_err(|error| invalid(format!("not a 64-bit Mach-O file: {error}")))?;
    let endian = header
        .endian()
        .map_err(|_| invalid("only little-endian 64-bit Mach-O core files are supported"))?;
    if header.filetype(endian) != macho::MH_CORE {
        return Err(invalid("the Mach-O file is not a core dump (MH_CORE)"));
    }
    if header.cputype(endian) != macho::CPU_TYPE_ARM64 {
        return Err(invalid(
            "only arm64 (AArch64) Mach-O core dumps are supported",
        ));
    }

    let mut commands = header
        .load_commands(endian, data, 0)
        .map_err(|error| invalid(format!("Mach-O load commands are malformed: {error}")))?;

    let mut segments = Vec::new();
    let mut raw_threads = Vec::new();
    let mut notes = MachoNotes::default();

    while let Some(command) = commands
        .next()
        .map_err(|error| invalid(format!("Mach-O load command is malformed: {error}")))?
    {
        match command.cmd() {
            macho::LC_SEGMENT_64 => {
                let (segment, _) = command
                    .segment_64()
                    .map_err(|error| invalid(format!("LC_SEGMENT_64 is malformed: {error}")))?
                    .ok_or_else(|| invalid("LC_SEGMENT_64 is malformed"))?;
                push_segment(&mut segments, segment, endian, len)?;
            }
            macho::LC_THREAD | macho::LC_UNIXTHREAD => {
                let raw = command.raw_data();
                let body = raw
                    .get(8..)
                    .ok_or_else(|| invalid("LC_THREAD command is truncated"))?;
                if let Some(parsed) = parse_thread_command(body)? {
                    raw_threads.push(parsed);
                }
            }
            macho::LC_NOTE => {
                let note = command
                    .data::<macho::NoteCommand<LittleEndian>>()
                    .map_err(|error| invalid(format!("LC_NOTE is malformed: {error}")))?;
                apply_note_command(data, len, note, endian, &mut notes)?;
            }
            _ => {}
        }
    }

    segments.sort_by_key(|segment| segment.start);
    if let Some((first, second)) = segments
        .iter()
        .zip(segments.iter().skip(1))
        .find(|(first, second)| first.end > second.start)
    {
        return Err(invalid(format!(
            "Mach-O core segments at {:#x} and {:#x} overlap",
            first.start, second.start
        )));
    }

    if raw_threads.is_empty() {
        return Err(invalid("Mach-O core has no arm64 LC_THREAD states"));
    }

    let mut images = notes.images;
    if images.is_empty()
        && let Some(spec) = notes.main_bin_spec
    {
        images.push(spec);
    }
    if images.is_empty() {
        images = scan_segments_for_macho_images(data, &segments);
    }

    let threads = finalize_threads(
        data,
        &segments,
        raw_threads,
        &notes.process_meta,
        notes.address_bits,
    );

    let default_name = default_process_name(&images);
    let process = CoreProcess {
        pid: notes.process_meta.pid.filter(|&pid| pid != 0).unwrap_or(1),
        name: notes.process_meta.name.unwrap_or(default_name).into(),
        arguments: notes.process_meta.arguments.unwrap_or_default().into(),
    };

    Ok(ParsedCore {
        target: TargetDescription::AARCH64_MACOS,
        address_bits: notes.address_bits,
        process,
        threads,
        auxv: Vec::new(),
        files: Vec::new(),
        macho_images: images,
        segments,
    })
}

fn default_process_name(images: &[MachoCoreImage]) -> String {
    images
        .iter()
        .find(|img| img.filetype == Some(macho::MH_EXECUTE))
        .or_else(|| images.first())
        .and_then(|img| img.path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[derive(Default)]
struct MachoNotes {
    address_bits: Option<u32>,
    images: Vec<MachoCoreImage>,
    main_bin_spec: Option<MachoCoreImage>,
    process_meta: ProcessMetadataNote,
    note_bytes: u64,
}

fn apply_note_command<'data, R: ReadRef<'data>>(
    data: R,
    len: u64,
    note: &macho::NoteCommand<LittleEndian>,
    endian: LittleEndian,
    notes: &mut MachoNotes,
) -> Result<(), CoreError> {
    let owner = trim_cstr(&note.data_owner);
    let offset = note.offset.get(endian);
    let size = note.size.get(endian);
    notes.note_bytes = notes.note_bytes.saturating_add(size);
    if notes.note_bytes > MAX_NOTE_BYTES {
        return Err(invalid("Mach-O LC_NOTE payloads exceed the supported size"));
    }
    let payload = read_note_slice(data, len, offset, size)?;
    match owner {
        b"addrable bits" => {
            if let Some(bits) = parse_addrable_bits(payload) {
                notes.address_bits = Some(bits);
            }
        }
        b"all image infos" => {
            notes.images = parse_all_image_infos(data, len, payload)?;
        }
        b"process metadata" => {
            notes.process_meta = parse_process_metadata(payload);
        }
        b"main bin spec" => {
            notes.main_bin_spec = parse_main_bin_spec(payload);
        }
        _ => {}
    }
    Ok(())
}

fn push_segment(
    segments: &mut Vec<CoreSegment>,
    segment: &macho::SegmentCommand64<LittleEndian>,
    endian: LittleEndian,
    file_len: u64,
) -> Result<(), CoreError> {
    let start = segment.vmaddr(endian);
    let memory_size = segment.vmsize(endian);
    let file_offset = segment.fileoff(endian);
    let file_size = segment.filesize(endian);
    if file_size > memory_size {
        return Err(invalid(format!(
            "Mach-O segment at {start:#x} saves more bytes than it maps"
        )));
    }
    if memory_size == 0 {
        return Ok(());
    }
    let end = start
        .checked_add(memory_size)
        .ok_or_else(|| invalid(format!("Mach-O segment at {start:#x} overflows")))?;
    file_offset
        .checked_add(file_size)
        .ok_or_else(|| invalid(format!("Mach-O segment at {start:#x} overflows")))?;
    let saved = file_size.min(file_len.saturating_sub(file_offset));
    let prot = segment.initprot.get(endian);
    let mut flags = 0_u32;
    if prot & VM_PROT_READ != 0 {
        flags |= elf::PF_R;
    }
    if prot & VM_PROT_WRITE != 0 {
        flags |= elf::PF_W;
    }
    if prot & VM_PROT_EXECUTE != 0 {
        flags |= elf::PF_X;
    }
    segments.push(CoreSegment {
        start,
        end,
        file_offset,
        recorded: file_size,
        saved,
        flags,
    });
    Ok(())
}

fn parse_thread_command(body: &[u8]) -> Result<Option<ParsedThread>, CoreError> {
    let mut offset = 0_usize;
    let mut regs: Option<aarch64::Registers> = None;
    let mut neon: Option<aarch64::FloatingRegisters> = None;
    let mut exception: Option<ArmExceptionState> = None;
    let mut tpidrro = 0_u64;

    while offset < body.len() {
        if body.len() - offset < 8 {
            return Err(invalid("LC_THREAD flavor header is truncated"));
        }
        let flavor = u32_at(body, offset)?;
        let count = u32_at(body, offset + 4)?;
        let byte_len = usize::try_from(count)
            .ok()
            .and_then(|c| c.checked_mul(4))
            .ok_or_else(|| invalid("LC_THREAD state count overflows"))?;
        let state_start = offset + 8;
        let state_end = state_start
            .checked_add(byte_len)
            .filter(|&end| end <= body.len())
            .ok_or_else(|| invalid("LC_THREAD state payload exceeds command size"))?;
        let state = body
            .get(state_start..state_end)
            .ok_or_else(|| invalid("LC_THREAD state payload is out of bounds"))?;
        offset = state_end;

        match flavor {
            ARM_THREAD_STATE64 => {
                regs = Some(parse_arm_thread_state64(state)?);
            }
            ARM_EXCEPTION_STATE64 => {
                if state.len() < ARM_EXCEPTION_STATE64_BYTES {
                    return Err(invalid(format!(
                        "ARM_EXCEPTION_STATE64 has {} bytes; expected at least {ARM_EXCEPTION_STATE64_BYTES}",
                        state.len()
                    )));
                }
                exception = Some(ArmExceptionState {
                    far: u64_at(state, 0)?,
                    esr: u64::from(u32_at(state, 8)?),
                    exception: u32_at(state, 12)?,
                });
            }
            ARM_EXCEPTION_STATE64_V2 => {
                if state.len() < ARM_EXCEPTION_STATE64_BYTES {
                    return Err(invalid(format!(
                        "ARM_EXCEPTION_STATE64_V2 has {} bytes; expected at least {ARM_EXCEPTION_STATE64_BYTES}",
                        state.len()
                    )));
                }
                exception = Some(ArmExceptionState {
                    far: u64_at(state, 0)?,
                    esr: u64_at(state, 8)?,
                    exception: 0,
                });
            }
            ARM_NEON_STATE64 => {
                neon = Some(parse_arm_neon_state64(state)?);
            }
            ARM_EXTENDED_TPIDRRO_FLAVOR if state.len() >= 8 => {
                tpidrro = u64_at(state, 0)?;
            }
            _ => {}
        }
    }

    Ok(regs.map(|regs| ParsedThread {
        regs,
        neon,
        exception,
        tpidrro,
    }))
}

fn parse_arm_thread_state64(state: &[u8]) -> Result<aarch64::Registers, CoreError> {
    if state.len() < ARM_THREAD_STATE64_BYTES {
        return Err(invalid(format!(
            "ARM_THREAD_STATE64 has {} bytes; expected at least {ARM_THREAD_STATE64_BYTES}",
            state.len()
        )));
    }
    let mut x = [0_u64; 29];
    for (index, slot) in x.iter_mut().enumerate() {
        *slot = u64_at(state, index * 8)?;
    }
    Ok(aarch64::Registers {
        x,
        fp: u64_at(state, 29 * 8)?,
        lr: u64_at(state, 30 * 8)?,
        sp: u64_at(state, 31 * 8)?,
        pc: u64_at(state, 32 * 8)?,
        cpsr: u32_at(state, 33 * 8)?,
        tpidrro: 0,
    })
}

fn parse_arm_neon_state64(state: &[u8]) -> Result<aarch64::FloatingRegisters, CoreError> {
    if state.len() < ARM_NEON_STATE64_MIN_BYTES {
        return Err(invalid(format!(
            "ARM_NEON_STATE64 has {} bytes; expected at least {ARM_NEON_STATE64_MIN_BYTES}",
            state.len()
        )));
    }
    let mut v = [[0_u8; 16]; 32];
    for (index, slot) in v.iter_mut().enumerate() {
        *slot = bytes_at::<16>(state, index * 16)?;
    }
    Ok(aarch64::FloatingRegisters {
        v,
        fpsr: u32_at(state, 512)?,
        fpcr: u32_at(state, 516)?,
    })
}

fn read_note_slice<'data, R: ReadRef<'data>>(
    data: R,
    file_len: u64,
    offset: u64,
    size: u64,
) -> Result<&'data [u8], CoreError> {
    let end = offset
        .checked_add(size)
        .ok_or_else(|| invalid("LC_NOTE offset overflows"))?;
    if end > file_len {
        return Err(invalid(
            "LC_NOTE payload lies past the end of the core file",
        ));
    }
    data.read_bytes_at(offset, size)
        .map_err(|()| invalid("LC_NOTE payload cannot be read"))
}

fn parse_addrable_bits(payload: &[u8]) -> Option<u32> {
    let version = u32_at(payload, 0).ok()?;
    let bits = match version {
        3 => u32_at(payload, 4).ok()?,
        4 => {
            let lowmem = u32_at(payload, 4).ok()?;
            let highmem = u32_at(payload, 8).ok()?;
            if (1..=64).contains(&lowmem) {
                lowmem
            } else {
                highmem
            }
        }
        _ => return None,
    };
    (1..=64).contains(&bits).then_some(bits)
}

fn parse_all_image_infos<'data, R: ReadRef<'data>>(
    data: R,
    file_len: u64,
    payload: &[u8],
) -> Result<Vec<MachoCoreImage>, CoreError> {
    if payload.len() < 24 {
        return Err(invalid("LC_NOTE 'all image infos' header is truncated"));
    }
    let version = u32_at(payload, 0)?;
    if version != 1 {
        return Err(invalid(format!(
            "unsupported 'all image infos' note version {version}"
        )));
    }
    let imgcount = usize::try_from(u32_at(payload, 4)?)
        .map_err(|_| invalid("'all image infos' image count overflows"))?;
    if imgcount > MAX_CORE_IMAGES {
        return Err(invalid(format!(
            "'all image infos' declares {imgcount} images (limit {MAX_CORE_IMAGES})"
        )));
    }
    let entries_fileoff = u64_at(payload, 8)?;
    let entries_size = u64::from(u32_at(payload, 16)?);
    if entries_size < 48 {
        return Err(invalid(
            "'all image infos' image_entry size is smaller than 48 bytes",
        ));
    }

    let mut images = Vec::with_capacity(imgcount.min(256));
    for index in 0..imgcount {
        let entry_off = entries_fileoff
            .checked_add((index as u64).saturating_mul(entries_size))
            .ok_or_else(|| invalid("'all image infos' entry offset overflows"))?;
        let entry = read_note_slice(data, file_len, entry_off, 48)?;

        let filepath_offset = u64_at(entry, 0)?;
        let uuid_raw = bytes_at::<16>(entry, 8)?;
        let uuid = uuid_raw.iter().any(|&b| b != 0).then_some(uuid_raw);
        let raw_load_address = u64_at(entry, 24)?;
        let seg_addrs_offset = u64_at(entry, 32)?;
        let segment_count = usize::try_from(u32_at(entry, 40)?)
            .map_err(|_| invalid("'all image infos' segment count overflows"))?;
        if segment_count > MAX_IMAGE_SEGMENTS {
            return Err(invalid(format!(
                "'all image infos' image {index} declares {segment_count} segments"
            )));
        }

        let path = if filepath_offset == 0 || filepath_offset == u64::MAX {
            PathBuf::new()
        } else {
            read_cstr_path(data, file_len, filepath_offset)?
        };

        let mut segments = Vec::with_capacity(segment_count.min(32));
        if segment_count > 0 && seg_addrs_offset != 0 && seg_addrs_offset != u64::MAX {
            let table_size = (segment_count as u64)
                .checked_mul(32)
                .ok_or_else(|| invalid("'all image infos' segment table size overflows"))?;
            let table = read_note_slice(data, file_len, seg_addrs_offset, table_size)?;
            for seg_idx in 0..segment_count {
                let base = seg_idx * 32;
                let seg_name =
                    String::from_utf8_lossy(trim_cstr(&bytes_at::<16>(table, base)?)).into_owned();
                let vmaddr = u64_at(table, base + 16)?;
                segments.push((seg_name, vmaddr));
            }
        }

        let load_address = if raw_load_address != u64::MAX {
            raw_load_address
        } else if let Some((_, addr)) = segments.iter().find(|(name, _)| name == "__TEXT") {
            *addr
        } else if let Some((_, addr)) = segments.first() {
            *addr
        } else {
            continue;
        };

        images.push(MachoCoreImage {
            path,
            load_address,
            uuid,
            segments,
            filetype: None,
        });
    }

    Ok(images)
}

fn read_cstr_path<'data, R: ReadRef<'data>>(
    data: R,
    file_len: u64,
    offset: u64,
) -> Result<PathBuf, CoreError> {
    if offset >= file_len {
        return Err(invalid(
            "'all image infos' filepath offset lies past end of file",
        ));
    }
    let avail = (file_len - offset).min(MAX_PATH_BYTES as u64);
    let bytes = data
        .read_bytes_at(offset, avail)
        .map_err(|()| invalid("'all image infos' filepath cannot be read"))?;
    let trimmed = bytes.split(|&b| b == 0).next().unwrap_or(bytes);
    Ok(PathBuf::from(OsStr::from_bytes(trimmed)))
}

fn parse_main_bin_spec(payload: &[u8]) -> Option<MachoCoreImage> {
    if payload.len() < 40 {
        return None;
    }
    let version = u32_at(payload, 0).ok()?;
    if version != 1 {
        return None;
    }
    let uuid_raw = bytes_at::<16>(payload, 8).ok()?;
    let uuid = uuid_raw.iter().any(|&b| b != 0).then_some(uuid_raw);
    let address = u64_at(payload, 32).ok()?;
    if address == u64::MAX {
        return None;
    }
    Some(MachoCoreImage {
        path: PathBuf::new(),
        load_address: address,
        uuid,
        segments: Vec::new(),
        filetype: Some(macho::MH_EXECUTE),
    })
}

fn parse_process_metadata(payload: &[u8]) -> ProcessMetadataNote {
    let trimmed = trim_cstr(payload);
    let Ok(text) = std::str::from_utf8(trimmed) else {
        return ProcessMetadataNote::default();
    };
    let text = text.trim();
    if text.starts_with('{')
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(text)
    {
        return parse_process_metadata_json(&value);
    }
    if text.contains("<plist") {
        return parse_process_metadata_plist(text);
    }
    ProcessMetadataNote::default()
}

fn parse_process_metadata_json(value: &serde_json::Value) -> ProcessMetadataNote {
    let mut meta = ProcessMetadataNote::default();
    let Some(obj) = value.as_object() else {
        return meta;
    };

    meta.pid = obj
        .get("pid")
        .or_else(|| obj.get("process_id"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok());
    meta.name = obj
        .get("name")
        .or_else(|| obj.get("process_name"))
        .or_else(|| obj.get("executable"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    meta.arguments = obj.get("argv").and_then(|argv| {
        argv.as_array().map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        })
    });
    if meta.arguments.is_none() {
        meta.arguments = obj
            .get("arguments")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
    }
    meta.signal = obj
        .get("signal")
        .and_then(serde_json::Value::as_i64)
        .and_then(|sig| i32::try_from(sig).ok());

    if let Some(threads) = obj.get("threads").and_then(serde_json::Value::as_array) {
        for entry in threads {
            let mut item = ThreadMetadataNote::default();
            if let Some(thread_obj) = entry.as_object() {
                item.tid = thread_obj
                    .get("thread_id")
                    .or_else(|| thread_obj.get("tid"))
                    .and_then(serde_json::Value::as_u64);
                item.name = thread_obj
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                item.tpidrro = thread_obj
                    .get("tpidrro_el0")
                    .or_else(|| thread_obj.get("tpidrro"))
                    .or_else(|| thread_obj.get("tsd_address"))
                    .and_then(serde_json::Value::as_u64);
                item.crashed = thread_obj
                    .get("crashed")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                item.signal = thread_obj
                    .get("signal")
                    .and_then(serde_json::Value::as_i64)
                    .and_then(|sig| i32::try_from(sig).ok());
            }
            meta.threads.push(item);
        }
    }

    meta
}

fn parse_process_metadata_plist(xml: &str) -> ProcessMetadataNote {
    ProcessMetadataNote {
        pid: plist_value_for_key(xml, "pid", "integer")
            .or_else(|| plist_value_for_key(xml, "process_id", "integer"))
            .and_then(|val| val.trim().parse::<u32>().ok()),
        name: plist_value_for_key(xml, "name", "string")
            .or_else(|| plist_value_for_key(xml, "process_name", "string"))
            .map(str::to_owned),
        arguments: plist_value_for_key(xml, "arguments", "string").map(str::to_owned),
        signal: plist_value_for_key(xml, "signal", "integer")
            .and_then(|val| val.trim().parse::<i32>().ok()),
        threads: Vec::new(),
    }
}

fn plist_value_for_key<'a>(xml: &'a str, key: &str, value_tag: &str) -> Option<&'a str> {
    let needle = format!("<key>{key}</key>");
    let start = xml.find(&needle)? + needle.len();
    let rest = xml.get(start..)?;
    let open = format!("<{value_tag}>");
    let close = format!("</{value_tag}>");
    let val_start = rest.find(&open)? + open.len();
    let tail = rest.get(val_start..)?;
    let val_end = tail.find(&close)?;
    tail.get(..val_end)
}

const fn strip_user_address(address: u64, address_bits: Option<u32>) -> u64 {
    if let Some(bits) = address_bits
        && bits > 0
        && bits < 64
        && ((address >> 55) & 1) == 0
    {
        return address & ((1_u64 << bits) - 1);
    }
    address
}

fn read_segment_bytes<'data, R: ReadRef<'data>>(
    data: R,
    segments: &[CoreSegment],
    address: u64,
    buffer: &mut [u8],
) -> bool {
    let mut done = 0_usize;
    while done < buffer.len() {
        let Some(current) = address.checked_add(done as u64) else {
            return false;
        };
        let index = segments.partition_point(|segment| segment.start <= current);
        let Some(segment) = index.checked_sub(1).and_then(|i| segments.get(i)) else {
            return false;
        };
        if current >= segment.end {
            return false;
        }
        let seg_offset = current - segment.start;
        if seg_offset >= segment.saved {
            return false;
        }
        let run = segment.saved - seg_offset;
        let count = usize::try_from(run)
            .unwrap_or(usize::MAX)
            .min(buffer.len() - done);
        let Ok(src) = data.read_bytes_at(segment.file_offset + seg_offset, count as u64) else {
            return false;
        };
        let Some(dst) = buffer.get_mut(done..done + count) else {
            return false;
        };
        dst.copy_from_slice(src);
        done += count;
    }
    true
}

fn read_segment_u64<'data, R: ReadRef<'data>>(
    data: R,
    segments: &[CoreSegment],
    address: u64,
) -> Option<u64> {
    let mut buf = [0_u8; 8];
    read_segment_bytes(data, segments, address, &mut buf).then(|| u64::from_le_bytes(buf))
}

/// Recovers the 64-bit Darwin `thread_id` from `struct _pthread` pointed to by
/// `tsd[0]` at `TPIDRRO_EL0 & !7`.
fn recover_pthread_tid<'data, R: ReadRef<'data>>(
    data: R,
    segments: &[CoreSegment],
    tpidrro: u64,
    address_bits: Option<u32>,
) -> Option<u64> {
    if tpidrro == 0 {
        return None;
    }
    let tsd_base = strip_user_address(tpidrro, address_bits) & !7;
    let pthread_ptr = read_segment_u64(data, segments, tsd_base)?;
    if pthread_ptr == 0
        || pthread_ptr > tsd_base
        || tsd_base.saturating_sub(pthread_ptr) > MAX_PTHREAD_HEADER_SPAN
    {
        return None;
    }
    let tid_addr = pthread_ptr.checked_add(PTHREAD_THREAD_ID_OFFSET)?;
    let tid = read_segment_u64(data, segments, tid_addr)?;
    (tid != 0).then_some(tid)
}

fn signal_from_arm_exception(exc: ArmExceptionState) -> Option<CoreSignal> {
    let ec = (exc.esr >> 26) & 0x3f;
    let iss = exc.esr & 0x01ff_ffff;

    let (number, fault_address) = match ec {
        // Instruction / Data abort from EL0 or EL1.
        0x20 | 0x21 | 0x24 | 0x25 => {
            let dfsc = iss & 0x3f;
            let sig = if dfsc == 0x21 { 10 } else { 11 }; // SIGBUS (10) vs SIGSEGV (11)
            (sig, Some(exc.far))
        }
        // SP/PC alignment fault.
        0x22 | 0x26 => (10, Some(exc.far)),
        // Breakpoint / software step / watchpoint / BRK.
        0x30..=0x35 | 0x3c => (5, (ec == 0x34 || ec == 0x35).then_some(exc.far)),
        // Trapped FP exception.
        0x2c => (8, None),
        // Illegal execution state.
        0x0e => (4, None),
        // Fallback to Mach exception type when ESR EC is zero/unknown.
        _ => match exc.exception {
            1 => (11, Some(exc.far)), // EXC_BAD_ACCESS -> SIGSEGV
            2 => (4, None),           // EXC_BAD_INSTRUCTION -> SIGILL
            3 => (8, None),           // EXC_ARITHMETIC -> SIGFPE
            6 => (5, None),           // EXC_BREAKPOINT -> SIGTRAP
            10 => (6, None),          // EXC_CRASH -> SIGABRT
            _ => return None,
        },
    };

    Some(CoreSignal {
        number,
        code: 0,
        fault_address,
        sender: None,
    })
}

fn finalize_threads<'data, R: ReadRef<'data>>(
    data: R,
    segments: &[CoreSegment],
    raw_threads: Vec<ParsedThread>,
    process_meta: &ProcessMetadataNote,
    address_bits: Option<u32>,
) -> Vec<CoreThread> {
    let mut used_tids = BTreeSet::new();
    let mut next_synthetic = 1_u64;
    let mut built = Vec::with_capacity(raw_threads.len());
    let mut crashed_index: Option<usize> = None;

    for (index, mut parsed) in raw_threads.into_iter().enumerate() {
        let meta = process_meta.threads.get(index);
        let tpidrro = if parsed.tpidrro != 0 {
            parsed.tpidrro
        } else {
            meta.and_then(|m| m.tpidrro).unwrap_or(0)
        };
        parsed.regs.pc = strip_user_address(parsed.regs.pc, address_bits);
        parsed.regs.lr = strip_user_address(parsed.regs.lr, address_bits);
        parsed.regs.tpidrro = strip_user_address(tpidrro, address_bits);

        let recovered_tid = meta
            .and_then(|m| m.tid)
            .filter(|&tid| tid != 0)
            .or_else(|| recover_pthread_tid(data, segments, tpidrro, address_bits));

        let tid = match recovered_tid {
            Some(tid) if used_tids.insert(tid) => tid,
            _ => {
                while !used_tids.insert(next_synthetic) {
                    next_synthetic = next_synthetic.saturating_add(1);
                }
                next_synthetic
            }
        };

        let meta_sig = meta.and_then(|m| m.signal).or({
            if index == 0 {
                process_meta.signal
            } else {
                None
            }
        });
        let signal = parsed
            .exception
            .and_then(signal_from_arm_exception)
            .or_else(|| {
                meta_sig.filter(|&sig| sig > 0).map(|number| CoreSignal {
                    number,
                    code: 0,
                    fault_address: None,
                    sender: None,
                })
            });
        let current_signal = signal
            .and_then(|s| u16::try_from(s.number).ok())
            .unwrap_or(0);

        if crashed_index.is_none()
            && (meta.is_some_and(|m| m.crashed)
                || (index > 0
                    && signal.is_some()
                    && built
                        .first()
                        .is_some_and(|t: &CoreThread| t.signal.is_none())))
        {
            crashed_index = Some(index);
        }

        built.push(CoreThread {
            tid,
            name: meta.and_then(|m| m.name.as_deref()).map(Arc::from),
            current_signal,
            registers: Registers::Aarch64(parsed.regs),
            fxsave: None,
            xstate: parsed.neon.map(FloatingRegisters::Aarch64),
            signal,
        });
    }

    if let Some(idx) = crashed_index
        && idx > 0
        && idx < built.len()
    {
        let crashed = built.remove(idx);
        built.insert(0, crashed);
    }

    built
}

/// Fallback for kernel `MH_CORE` files that omit `LC_NOTE "all image infos"`:
/// scans saved readable segments for in-memory arm64 Mach-O headers
/// (`MH_EXECUTE`, `MH_DYLINKER`, `MH_DYLIB`, `MH_BUNDLE`).
fn scan_segments_for_macho_images<'data, R: ReadRef<'data>>(
    data: R,
    segments: &[CoreSegment],
) -> Vec<MachoCoreImage> {
    let mut found = Vec::new();
    let mut seen_addrs = BTreeSet::new();
    let mut pages_scanned = 0_usize;

    for segment in segments {
        if segment.saved < 32 || (segment.flags & elf::PF_R) == 0 {
            continue;
        }
        let mut offset = 0_u64;
        while offset + 32 <= segment.saved && pages_scanned < MAX_SCAN_PAGES {
            pages_scanned += 1;
            let va = segment.start + offset;
            if let Ok(magic) = data.read_bytes_at(segment.file_offset + offset, 4)
                && magic == [0xcf, 0xfa, 0xed, 0xfe]
                && seen_addrs.insert(va)
                && let Some(image) = parse_in_memory_macho_header(
                    data,
                    segment.file_offset + offset,
                    segment.saved - offset,
                    va,
                )
            {
                found.push(image);
            }
            offset = offset.saturating_add(SCAN_STEP);
        }
    }

    found
}

fn parse_in_memory_macho_header<'data, R: ReadRef<'data>>(
    data: R,
    file_offset: u64,
    avail: u64,
    load_address: u64,
) -> Option<MachoCoreImage> {
    let header_slice = SliceRef::new(data, file_offset, avail.min(MAX_IN_MEMORY_HEADER));
    let header = macho::MachHeader64::<LittleEndian>::parse(header_slice, 0).ok()?;
    let endian = header.endian().ok()?;
    if header.cputype(endian) != macho::CPU_TYPE_ARM64 {
        return None;
    }
    let filetype = header.filetype(endian);
    if !matches!(
        filetype,
        macho::MH_EXECUTE | macho::MH_DYLIB | macho::MH_DYLINKER | macho::MH_BUNDLE
    ) {
        return None;
    }

    let mut uuid = None;
    let mut path = PathBuf::new();
    let mut raw_segments = Vec::new();
    let mut commands = header.load_commands(endian, header_slice, 0).ok()?;
    while let Ok(Some(cmd)) = commands.next() {
        match cmd.cmd() {
            macho::LC_UUID => {
                if let Ok(Some(cmd_uuid)) = cmd.uuid() {
                    uuid = Some(cmd_uuid.uuid);
                }
            }
            macho::LC_ID_DYLIB => {
                if let Ok(dylib) = cmd.data::<macho::DylibCommand<LittleEndian>>()
                    && let Ok(name) = cmd.string(endian, dylib.dylib.name)
                {
                    path = PathBuf::from(OsStr::from_bytes(name));
                }
            }
            macho::LC_LOAD_DYLINKER => {
                if path.as_os_str().is_empty()
                    && filetype == macho::MH_DYLINKER
                    && let Ok(dl) = cmd.data::<macho::DylinkerCommand<LittleEndian>>()
                    && let Ok(name) = cmd.string(endian, dl.name)
                {
                    path = PathBuf::from(OsStr::from_bytes(name));
                }
            }
            macho::LC_SEGMENT_64 => {
                if let Ok(Some((seg, _))) = cmd.segment_64() {
                    let name = String::from_utf8_lossy(trim_cstr(&seg.segname)).into_owned();
                    if name != "__PAGEZERO" {
                        raw_segments.push((name, seg.vmaddr(endian)));
                    }
                }
            }
            _ => {}
        }
    }

    if path.as_os_str().is_empty() && filetype == macho::MH_DYLINKER {
        path = PathBuf::from("/usr/lib/dyld");
    }

    let text_vmaddr = raw_segments
        .iter()
        .find(|(name, _)| name == "__TEXT")
        .map_or(load_address, |(_, vmaddr)| *vmaddr);
    let slide = load_address.wrapping_sub(text_vmaddr);
    let segments = raw_segments
        .into_iter()
        .map(|(name, vmaddr)| (name, vmaddr.wrapping_add(slide)))
        .collect();

    Some(MachoCoreImage {
        path,
        load_address,
        uuid,
        segments,
        filetype: Some(filetype),
    })
}

pub fn fuzz(data: &[u8]) {
    let _ = macho_uuid(data);
    let _ = super::macho_modules::macho_filetype(data);
    let Ok(core) = CoreDump::from_macho_bytes(data.into()) else {
        return;
    };

    let _ = core.address_bits();
    let backings = super::macho_modules::fuzz_modules(&core, data);
    let _ = super::macho_modules::collect_active_code_addresses(&core);
    let core = Arc::new(core);
    let memory = CoreMemory::new(Arc::clone(&core), backings);
    for address in core
        .segments()
        .iter()
        .flat_map(|segment| [segment.start, segment.end.saturating_sub(1)])
        .chain(core.macho_images().iter().map(|img| img.load_address))
        .take(64)
    {
        let mut buffer = [0_u8; 64];
        let _ = memory.read(address.saturating_sub(8), &mut buffer);
    }
}

pub(super) fn trim_cstr(bytes: &[u8]) -> &[u8] {
    bytes.split(|&byte| byte == 0).next().unwrap_or(bytes)
}

fn bytes_at<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N], CoreError> {
    bytes
        .get(offset..)
        .and_then(<[u8]>::first_chunk::<N>)
        .copied()
        .ok_or_else(|| invalid("a Mach-O core field lies past the end of its buffer"))
}

fn u32_at(bytes: &[u8], offset: usize) -> Result<u32, CoreError> {
    Ok(u32::from_le_bytes(bytes_at(bytes, offset)?))
}

pub(super) fn u64_at(bytes: &[u8], offset: usize) -> Result<u64, CoreError> {
    Ok(u64::from_le_bytes(bytes_at(bytes, offset)?))
}

#[cfg(test)]
pub(super) mod writer {
    //! Pure-Rust Mach-O `MH_CORE` builder for hermetic unit, property, and
    //! cross-OS golden fixture tests.

    use object::macho;

    use super::{
        ARM_EXCEPTION_STATE64, ARM_EXTENDED_TPIDRRO_FLAVOR, ARM_NEON_STATE64, ARM_THREAD_STATE64,
        VM_PROT_EXECUTE, VM_PROT_READ, VM_PROT_WRITE,
    };
    use crate::arch::aarch64;

    #[derive(Clone, Default)]
    pub struct TestThread {
        pub(crate) regs: aarch64::Registers,
        pub(crate) exception: Option<(u64, u32, u32)>, // (far, esr, exception)
        pub(crate) neon: Option<aarch64::FloatingRegisters>,
        pub(crate) tpidrro_flavor: Option<u64>,
    }

    #[derive(Clone)]
    pub struct TestSegment {
        pub(crate) vmaddr: u64,
        pub(crate) vmsize: u64,
        pub(crate) initprot: u32,
        pub(crate) data: Vec<u8>,
    }

    impl TestSegment {
        pub(crate) fn rw(vmaddr: u64, data: Vec<u8>) -> Self {
            let vmsize = data.len() as u64;
            Self {
                vmaddr,
                vmsize,
                initprot: VM_PROT_READ | VM_PROT_WRITE,
                data,
            }
        }

        pub(crate) fn rx(vmaddr: u64, data: Vec<u8>) -> Self {
            let vmsize = data.len() as u64;
            Self {
                vmaddr,
                vmsize,
                initprot: VM_PROT_READ | VM_PROT_EXECUTE,
                data,
            }
        }
    }

    #[derive(Clone)]
    pub struct TestImageInfo {
        pub(crate) path: String,
        pub(crate) uuid: [u8; 16],
        pub(crate) load_address: u64,
        pub(crate) segments: Vec<(String, u64)>,
    }

    #[derive(Default)]
    pub struct MachoCoreBuilder {
        pub(crate) threads: Vec<TestThread>,
        pub(crate) segments: Vec<TestSegment>,
        pub(crate) addrable_bits_v3: Option<u32>,
        pub(crate) addrable_bits_v4: Option<(u32, u32)>,
        pub(crate) image_infos: Vec<TestImageInfo>,
        pub(crate) process_metadata: Option<Vec<u8>>,
        pub(crate) main_bin_spec: Option<([u8; 16], u64)>,
    }

    impl MachoCoreBuilder {
        #[expect(
            clippy::too_many_lines,
            reason = "test Mach-O core builder serializing load commands, thread states, and segments sequentially"
        )]
        pub(crate) fn build(&self) -> Vec<u8> {
            let mut thread_cmds: Vec<Vec<u8>> = Vec::new();
            for thread in &self.threads {
                let mut body = Vec::new();
                // Flavor 6: ARM_THREAD_STATE64 (68 * 4 = 272 bytes)
                body.extend_from_slice(&ARM_THREAD_STATE64.to_le_bytes());
                body.extend_from_slice(&68_u32.to_le_bytes());
                for x in thread.regs.x {
                    body.extend_from_slice(&x.to_le_bytes());
                }
                body.extend_from_slice(&thread.regs.fp.to_le_bytes());
                body.extend_from_slice(&thread.regs.lr.to_le_bytes());
                body.extend_from_slice(&thread.regs.sp.to_le_bytes());
                body.extend_from_slice(&thread.regs.pc.to_le_bytes());
                body.extend_from_slice(&thread.regs.cpsr.to_le_bytes());
                body.extend_from_slice(&0_u32.to_le_bytes());

                if let Some((far, esr, exc)) = thread.exception {
                    body.extend_from_slice(&ARM_EXCEPTION_STATE64.to_le_bytes());
                    body.extend_from_slice(&4_u32.to_le_bytes());
                    body.extend_from_slice(&far.to_le_bytes());
                    body.extend_from_slice(&esr.to_le_bytes());
                    body.extend_from_slice(&exc.to_le_bytes());
                }

                if let Some(neon) = &thread.neon {
                    // 132 * 4 = 528 bytes (32*16 + fpsr + fpcr + 8-byte struct padding)
                    body.extend_from_slice(&ARM_NEON_STATE64.to_le_bytes());
                    body.extend_from_slice(&132_u32.to_le_bytes());
                    for reg in &neon.v {
                        body.extend_from_slice(reg);
                    }
                    body.extend_from_slice(&neon.fpsr.to_le_bytes());
                    body.extend_from_slice(&neon.fpcr.to_le_bytes());
                    body.extend_from_slice(&0_u64.to_le_bytes());
                }

                if let Some(tpidrro) = thread.tpidrro_flavor {
                    body.extend_from_slice(&ARM_EXTENDED_TPIDRRO_FLAVOR.to_le_bytes());
                    body.extend_from_slice(&2_u32.to_le_bytes());
                    body.extend_from_slice(&tpidrro.to_le_bytes());
                }

                let mut cmd = Vec::with_capacity(8 + body.len());
                cmd.extend_from_slice(&macho::LC_THREAD.to_le_bytes());
                cmd.extend_from_slice(&u32::try_from(8 + body.len()).unwrap().to_le_bytes());
                cmd.extend_from_slice(&body);
                thread_cmds.push(cmd);
            }

            let mut note_specs: Vec<(&str, Vec<u8>)> = Vec::new();
            if let Some(bits) = self.addrable_bits_v3 {
                let mut payload = Vec::with_capacity(16);
                payload.extend_from_slice(&3_u32.to_le_bytes());
                payload.extend_from_slice(&bits.to_le_bytes());
                payload.extend_from_slice(&0_u64.to_le_bytes());
                note_specs.push(("addrable bits", payload));
            } else if let Some((low, high)) = self.addrable_bits_v4 {
                let mut payload = Vec::with_capacity(16);
                payload.extend_from_slice(&4_u32.to_le_bytes());
                payload.extend_from_slice(&low.to_le_bytes());
                payload.extend_from_slice(&high.to_le_bytes());
                payload.extend_from_slice(&0_u32.to_le_bytes());
                note_specs.push(("addrable bits", payload));
            }
            if let Some(meta) = &self.process_metadata {
                note_specs.push(("process metadata", meta.clone()));
            }
            if let Some((uuid, addr)) = self.main_bin_spec {
                let mut payload = Vec::with_capacity(40);
                payload.extend_from_slice(&1_u32.to_le_bytes());
                payload.extend_from_slice(&0_u32.to_le_bytes());
                payload.extend_from_slice(&uuid);
                payload.extend_from_slice(&14_u64.to_le_bytes());
                payload.extend_from_slice(&addr.to_le_bytes());
                note_specs.push(("main bin spec", payload));
            }

            let has_aii = !self.image_infos.is_empty();
            let ncmds =
                thread_cmds.len() + note_specs.len() + usize::from(has_aii) + self.segments.len();
            let sizeofcmds: usize = thread_cmds.iter().map(Vec::len).sum::<usize>()
                + (note_specs.len() + usize::from(has_aii)) * 40
                + self.segments.len() * 72;

            let mut data_off = (32 + sizeofcmds).next_multiple_of(16);
            let mut note_cmds = Vec::new();
            let mut payloads: Vec<(usize, Vec<u8>)> = Vec::new();

            for (owner, payload) in note_specs {
                let off = data_off;
                let size = payload.len();
                note_cmds.push(encode_note_cmd(owner, off as u64, size as u64));
                payloads.push((off, payload));
                data_off = (off + size).next_multiple_of(16);
            }

            if has_aii {
                let aii_off = data_off;
                let aii_payload = build_all_image_infos_payload(aii_off as u64, &self.image_infos);
                let size = aii_payload.len();
                note_cmds.push(encode_note_cmd(
                    "all image infos",
                    aii_off as u64,
                    size as u64,
                ));
                payloads.push((aii_off, aii_payload));
                data_off = (aii_off + size).next_multiple_of(16);
            }

            let mut seg_cmds = Vec::new();
            for seg in &self.segments {
                let off = if seg.data.is_empty() { 0 } else { data_off };
                let filesize = seg.data.len() as u64;
                let mut cmd = Vec::with_capacity(72);
                cmd.extend_from_slice(&macho::LC_SEGMENT_64.to_le_bytes());
                cmd.extend_from_slice(&72_u32.to_le_bytes());
                cmd.extend_from_slice(&[0_u8; 16]);
                cmd.extend_from_slice(&seg.vmaddr.to_le_bytes());
                cmd.extend_from_slice(&seg.vmsize.to_le_bytes());
                cmd.extend_from_slice(&(off as u64).to_le_bytes());
                cmd.extend_from_slice(&filesize.to_le_bytes());
                cmd.extend_from_slice(&seg.initprot.to_le_bytes());
                cmd.extend_from_slice(&seg.initprot.to_le_bytes());
                cmd.extend_from_slice(&0_u32.to_le_bytes());
                cmd.extend_from_slice(&0_u32.to_le_bytes());
                seg_cmds.push(cmd);
                if !seg.data.is_empty() {
                    payloads.push((off, seg.data.clone()));
                    data_off = (off + seg.data.len()).next_multiple_of(16);
                }
            }

            let mut out = vec![0_u8; data_off];
            let mut hdr = Vec::with_capacity(32);
            hdr.extend_from_slice(&macho::MH_MAGIC_64.to_le_bytes());
            hdr.extend_from_slice(&macho::CPU_TYPE_ARM64.to_le_bytes());
            hdr.extend_from_slice(&0_u32.to_le_bytes());
            hdr.extend_from_slice(&macho::MH_CORE.to_le_bytes());
            hdr.extend_from_slice(&u32::try_from(ncmds).unwrap().to_le_bytes());
            hdr.extend_from_slice(&u32::try_from(sizeofcmds).unwrap().to_le_bytes());
            hdr.extend_from_slice(&0_u32.to_le_bytes());
            hdr.extend_from_slice(&0_u32.to_le_bytes());

            let mut pos = 0;
            out[pos..pos + 32].copy_from_slice(&hdr);
            pos += 32;
            for cmd in thread_cmds.iter().chain(&note_cmds).chain(&seg_cmds) {
                out[pos..pos + cmd.len()].copy_from_slice(cmd);
                pos += cmd.len();
            }
            for (off, bytes) in payloads {
                out[off..off + bytes.len()].copy_from_slice(&bytes);
            }
            out
        }
    }

    fn encode_note_cmd(owner: &str, offset: u64, size: u64) -> Vec<u8> {
        let mut name = [0_u8; 16];
        let raw = owner.as_bytes();
        let len = raw.len().min(16);
        name[..len].copy_from_slice(&raw[..len]);
        let mut cmd = Vec::with_capacity(40);
        cmd.extend_from_slice(&macho::LC_NOTE.to_le_bytes());
        cmd.extend_from_slice(&40_u32.to_le_bytes());
        cmd.extend_from_slice(&name);
        cmd.extend_from_slice(&offset.to_le_bytes());
        cmd.extend_from_slice(&size.to_le_bytes());
        cmd
    }

    fn build_all_image_infos_payload(base_off: u64, infos: &[TestImageInfo]) -> Vec<u8> {
        let header_size = 24_u64;
        let entry_size = 48_u64;
        let entries_off = base_off + header_size;
        let mut tail_off = entries_off + (infos.len() as u64) * entry_size;
        let mut entries = Vec::with_capacity(infos.len() * 48);
        let mut tail = Vec::new();

        for info in infos {
            let seg_off = if info.segments.is_empty() {
                0
            } else {
                let off = tail_off;
                for (name, vmaddr) in &info.segments {
                    let mut segname = [0_u8; 16];
                    let bytes = name.as_bytes();
                    let n = bytes.len().min(16);
                    segname[..n].copy_from_slice(&bytes[..n]);
                    tail.extend_from_slice(&segname);
                    tail.extend_from_slice(&vmaddr.to_le_bytes());
                    tail.extend_from_slice(&0_u64.to_le_bytes());
                }
                tail_off += (info.segments.len() as u64) * 32;
                off
            };

            let path_off = if info.path.is_empty() {
                u64::MAX
            } else {
                let off = tail_off;
                tail.extend_from_slice(info.path.as_bytes());
                tail.push(0);
                tail_off += info.path.len() as u64 + 1;
                off
            };

            entries.extend_from_slice(&path_off.to_le_bytes());
            entries.extend_from_slice(&info.uuid);
            entries.extend_from_slice(&info.load_address.to_le_bytes());
            entries.extend_from_slice(&seg_off.to_le_bytes());
            entries.extend_from_slice(&u32::try_from(info.segments.len()).unwrap().to_le_bytes());
            entries.extend_from_slice(&0_u32.to_le_bytes());
        }

        let mut payload = Vec::with_capacity(24 + entries.len() + tail.len());
        payload.extend_from_slice(&1_u32.to_le_bytes());
        payload.extend_from_slice(&u32::try_from(infos.len()).unwrap().to_le_bytes());
        payload.extend_from_slice(&entries_off.to_le_bytes());
        payload.extend_from_slice(&48_u32.to_le_bytes());
        payload.extend_from_slice(&0_u32.to_le_bytes());
        payload.extend_from_slice(&entries);
        payload.extend_from_slice(&tail);
        payload
    }
}
