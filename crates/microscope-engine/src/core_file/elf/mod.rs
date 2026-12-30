use std::ffi::OsStr;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::sync::Arc;

use object::elf;
use object::read::elf::{ElfFile64, FileHeader as _, Note, NoteIterator, ProgramHeader as _};
use object::{LittleEndian, ReadRef};
use zerocopy::little_endian::{I32, U16, U64};
use zerocopy::{FromBytes, Immutable, KnownLayout, Unaligned};

use crate::arch::x86_64::{
    ELF_MACHINE, FLOATING_REGISTERS_SIZE, GENERAL_REGISTER_COUNT, PRSTATUS_SIZE,
};
use crate::arch::{FloatingRegisters, Registers};
use crate::{ImageAddress, LoadBias, VirtualAddress};

use super::model::{
    Arm64FpRegsRaw, Arm64ThreadRegsRaw, CONTENT_COMPARE_CHUNK, c_string_bytes, finalize_segments,
    push_checked_segment, strip_deleted,
};
pub use super::model::{
    CoreDump, CoreError, CoreFileMapping, CoreMemory, CoreMemoryError, CoreProcess, CoreSegment,
    CoreSignal, CoreThread, FileBacking, ImageMappings, ParsedCore, image_mappings, invalid,
};

const AARCH64_PRSTATUS_SIZE: usize = 392;
const AARCH64_PRFPREG_SIZE: usize = 528;
const NT_ARM_TLS: u32 = 0x401;
const PRPSINFO_SIZE: usize = 136;
const SIGINFO_SIZE: usize = 128;

const MAX_NOTE_BYTES: u64 = 256 * 1024 * 1024;
const PAGE_SIZE: u64 = 4096;
const ELF_MAGIC: [u8; 4] = *b"\x7fELF";

const MAX_BUILD_ID_NOTES: u64 = 64 * 1024;

const MAX_RECORDED_HEADER: u64 = 64 * 1024;

pub const AT_PHDR: u64 = 3;

pub const AT_ENTRY: u64 = 9;

#[repr(C)]
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
struct PrstatusHeaderRaw {
    _pad0: [u8; 12],
    cursig: U16,
    _pad1: [u8; 18],
    pid: I32,
    _pad2: [u8; 76],
}

#[repr(C)]
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
struct PrstatusX86_64Raw {
    header: PrstatusHeaderRaw,
    regs: [U64; GENERAL_REGISTER_COUNT],
    _pad: [u8; 8],
}

#[repr(C)]
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
struct PrstatusAarch64Raw {
    header: PrstatusHeaderRaw,
    regs: Arm64ThreadRegsRaw,
    _pad: [u8; 8],
}

#[repr(C)]
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
struct PrpsinfoRaw {
    _pad0: [u8; 24],
    pid: I32,
    _pad1: [u8; 12],
    name: [u8; 16],
    arguments: [u8; 80],
}

#[repr(C)]
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
struct AuxvEntryRaw {
    key: U64,
    value: U64,
}

#[repr(C)]
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
struct NtFileHeaderRaw {
    count: U64,
    page_size: U64,
}

#[repr(C)]
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
struct NtFileEntryRaw {
    start: U64,
    end: U64,
    file_offset_pages: U64,
}

const _: () = {
    assert!(std::mem::size_of::<PrstatusHeaderRaw>() == 112);
    assert!(std::mem::size_of::<PrstatusX86_64Raw>() == PRSTATUS_SIZE);
    assert!(std::mem::size_of::<PrstatusAarch64Raw>() == AARCH64_PRSTATUS_SIZE);
    assert!(std::mem::size_of::<PrpsinfoRaw>() == PRPSINFO_SIZE);
};

pub(super) fn parse_elf<'data, R: ReadRef<'data>>(
    data: R,
    len: u64,
) -> Result<ParsedCore, CoreError> {
    let header = elf::FileHeader64::<LittleEndian>::parse(data)
        .map_err(|error| invalid(format!("not a 64-bit ELF file: {error}")))?;
    let endian = header
        .endian()
        .map_err(|_| invalid("only little-endian core files are supported"))?;
    if header.e_type.get(endian) != elf::ET_CORE {
        return Err(invalid("the ELF file is not a core dump"));
    }

    let machine = header.e_machine.get(endian);
    let target = match machine {
        ELF_MACHINE => crate::TargetDescription::X86_64,
        elf::EM_AARCH64 => crate::TargetDescription::AARCH64_LINUX,
        _ => return Err(invalid("only x86-64 and AArch64 core dumps are supported")),
    };

    let program_headers = header
        .program_headers(endian, data)
        .map_err(|error| invalid(format!("program headers are malformed: {error}")))?;

    let mut segments = Vec::new();
    let mut notes = NoteState::default();
    let mut note_bytes = 0_u64;

    for program_header in program_headers {
        match program_header.p_type(endian) {
            elf::PT_LOAD => push_checked_segment(
                &mut segments,
                "load segment",
                program_header.p_vaddr(endian),
                program_header.p_memsz(endian),
                program_header.p_offset(endian),
                program_header.p_filesz(endian),
                len,
                program_header.p_flags(endian),
            )?,
            elf::PT_NOTE => {
                note_bytes = note_bytes.saturating_add(program_header.p_filesz(endian));
                if note_bytes > MAX_NOTE_BYTES {
                    return Err(invalid("note segments exceed the supported size"));
                }

                let mut iterator = program_header
                    .notes(endian, data)
                    .map_err(|error| invalid(format!("note segment is malformed: {error}")))?
                    .ok_or_else(|| invalid("note segment is malformed"))?;
                parse_notes(&mut iterator, machine, &mut notes)?;
            }
            _ => {}
        }
    }

    finalize_segments(&mut segments, "load segments")?;

    let process = notes
        .process
        .ok_or_else(|| invalid("core has no NT_PRPSINFO process note"))?;
    if notes.threads.is_empty() {
        return Err(invalid("core has no NT_PRSTATUS thread notes"));
    }

    Ok(ParsedCore {
        target,
        address_bits: None,
        process,
        threads: notes.threads,
        auxv: notes.auxv.unwrap_or_default(),
        files: notes.files.unwrap_or_default(),
        macho_images: Vec::new(),
        segments,
    })
}

#[derive(Default)]
struct NoteState {
    process: Option<CoreProcess>,
    threads: Vec<CoreThread>,
    auxv: Option<Vec<(u64, u64)>>,
    files: Option<Vec<CoreFileMapping>>,
}

fn parse_notes(
    iterator: &mut NoteIterator<'_, elf::FileHeader64<LittleEndian>>,
    machine: u16,
    state: &mut NoteState,
) -> Result<(), CoreError> {
    while let Some(note) = iterator
        .next()
        .map_err(|error| invalid(format!("note is malformed: {error}")))?
    {
        if note.name() == b"LINUX" {
            if machine == ELF_MACHINE
                && note.n_type(LittleEndian) == elf::NT_X86_XSTATE
                && let Some(xstate) = FloatingRegisters::from_xstate(note.desc())
            {
                let thread = current_thread(state, "NT_X86_XSTATE")?;
                if thread.xstate.replace(xstate).is_some() {
                    return Err(invalid(format!(
                        "thread {} has two NT_X86_XSTATE notes",
                        thread.tid
                    )));
                }
            } else if machine == elf::EM_AARCH64 && note.n_type(LittleEndian) == NT_ARM_TLS {
                let tls_ptr = U64::read_from_bytes(note.desc())
                    .map_err(|_| {
                        invalid(format!(
                            "NT_ARM_TLS has {} bytes; expected 8",
                            note.desc().len()
                        ))
                    })?
                    .get();
                let thread = current_thread(state, "NT_ARM_TLS")?;
                thread.registers.set_thread_pointer(tls_ptr);
            }
            continue;
        }

        if note.name() != b"CORE" {
            continue;
        }

        let descriptor = note.desc();
        match note.n_type(LittleEndian) {
            elf::NT_PRSTATUS => {
                let thread = match machine {
                    elf::EM_AARCH64 => parse_prstatus_aarch64(descriptor)?,
                    _ => parse_prstatus(descriptor)?,
                };
                if state.threads.iter().any(|known| known.tid == thread.tid) {
                    return Err(invalid(format!("thread {} is described twice", thread.tid)));
                }

                state.threads.push(thread);
            }
            elf::NT_PRFPREG => {
                let thread = current_thread(state, "NT_FPREGSET")?;
                if machine == elf::EM_AARCH64 {
                    let neon = parse_prfpreg_aarch64(descriptor)?;
                    if thread.xstate.replace(neon).is_some() {
                        return Err(invalid(format!(
                            "thread {} has two NT_FPREGSET notes",
                            thread.tid
                        )));
                    }
                } else {
                    let fxsave: [u8; FLOATING_REGISTERS_SIZE] =
                        descriptor.try_into().map_err(|_| {
                            invalid(format!(
                                "NT_FPREGSET has {} bytes; expected {FLOATING_REGISTERS_SIZE}",
                                descriptor.len()
                            ))
                        })?;
                    if thread.fxsave.replace(Arc::new(fxsave)).is_some() {
                        return Err(invalid(format!(
                            "thread {} has two NT_FPREGSET notes",
                            thread.tid
                        )));
                    }
                }
            }
            elf::NT_SIGINFO => {
                let signal = parse_siginfo(descriptor)?;
                let thread = current_thread(state, "NT_SIGINFO")?;
                if thread.signal.replace(signal).is_some() {
                    return Err(invalid(format!(
                        "thread {} has two NT_SIGINFO notes",
                        thread.tid
                    )));
                }
            }
            elf::NT_PRPSINFO if state.process.replace(parse_prpsinfo(descriptor)?).is_some() => {
                return Err(invalid("core has two NT_PRPSINFO notes"));
            }
            elf::NT_AUXV if state.auxv.replace(parse_auxv(descriptor)?).is_some() => {
                return Err(invalid("core has two NT_AUXV notes"));
            }
            elf::NT_FILE if state.files.replace(parse_files(descriptor)?).is_some() => {
                return Err(invalid("core has two NT_FILE notes"));
            }
            _ => {}
        }
    }

    Ok(())
}

fn current_thread<'a>(
    state: &'a mut NoteState,
    note: &str,
) -> Result<&'a mut CoreThread, CoreError> {
    state
        .threads
        .last_mut()
        .ok_or_else(|| invalid(format!("{note} precedes every NT_PRSTATUS note")))
}

fn c_string(bytes: &[u8]) -> Arc<str> {
    String::from_utf8_lossy(c_string_bytes(bytes)).into()
}

fn prstatus_thread(
    header: &PrstatusHeaderRaw,
    registers: &Registers,
) -> Result<CoreThread, CoreError> {
    let tid = u32::try_from(header.pid.get())
        .ok()
        .filter(|tid| *tid != 0)
        .ok_or_else(|| invalid("NT_PRSTATUS names an invalid thread identifier"))?;
    Ok(CoreThread {
        tid: u64::from(tid),
        name: None,
        current_signal: header.cursig.get(),
        registers: *registers,
        fxsave: None,
        xstate: None,
        signal: None,
    })
}

fn parse_prstatus(bytes: &[u8]) -> Result<CoreThread, CoreError> {
    let raw = PrstatusX86_64Raw::ref_from_bytes(bytes).map_err(|_| {
        invalid(format!(
            "NT_PRSTATUS has {} bytes; expected {PRSTATUS_SIZE}",
            bytes.len()
        ))
    })?;
    prstatus_thread(
        &raw.header,
        &Registers::from_general_registers(raw.regs.map(U64::get)),
    )
}

fn parse_prstatus_aarch64(bytes: &[u8]) -> Result<CoreThread, CoreError> {
    let raw = PrstatusAarch64Raw::ref_from_bytes(bytes).map_err(|_| {
        invalid(format!(
            "NT_PRSTATUS has {} bytes; expected {AARCH64_PRSTATUS_SIZE}",
            bytes.len()
        ))
    })?;
    prstatus_thread(&raw.header, &Registers::Aarch64(raw.regs.to_registers()))
}

fn parse_prfpreg_aarch64(bytes: &[u8]) -> Result<FloatingRegisters, CoreError> {
    if bytes.len() != AARCH64_PRFPREG_SIZE {
        return Err(invalid(format!(
            "NT_FPREGSET has {} bytes; expected {AARCH64_PRFPREG_SIZE}",
            bytes.len()
        )));
    }
    let (raw, _) =
        Arm64FpRegsRaw::ref_from_prefix(bytes).map_err(|_| invalid("NT_FPREGSET is malformed"))?;
    Ok(FloatingRegisters::Aarch64(raw.to_floating_registers()))
}

fn parse_siginfo(bytes: &[u8]) -> Result<CoreSignal, CoreError> {
    let bytes = <&[u8; SIGINFO_SIZE]>::try_from(bytes).map_err(|_| {
        invalid(format!(
            "NT_SIGINFO has {} bytes; expected {SIGINFO_SIZE}",
            bytes.len()
        ))
    })?;
    let (number, metadata) = crate::target::events::decode_siginfo(bytes);
    Ok(CoreSignal {
        number,
        code: metadata.code,
        fault_address: metadata.fault_address,
        sender: metadata.sender,
    })
}

fn parse_prpsinfo(bytes: &[u8]) -> Result<CoreProcess, CoreError> {
    let raw = PrpsinfoRaw::ref_from_bytes(bytes).map_err(|_| {
        invalid(format!(
            "NT_PRPSINFO has {} bytes; expected {PRPSINFO_SIZE}",
            bytes.len()
        ))
    })?;
    let pid = u32::try_from(raw.pid.get())
        .ok()
        .filter(|pid| *pid != 0)
        .ok_or_else(|| invalid("NT_PRPSINFO names an invalid process identifier"))?;
    Ok(CoreProcess {
        pid,
        name: c_string(&raw.name),
        arguments: c_string(&raw.arguments).trim_end().into(),
    })
}

fn parse_auxv(bytes: &[u8]) -> Result<Vec<(u64, u64)>, CoreError> {
    let entries = <[AuxvEntryRaw]>::ref_from_bytes(bytes)
        .map_err(|_| invalid("NT_AUXV is not a whole number of entries"))?;
    let mut pairs = Vec::with_capacity(entries.len());
    for entry in entries {
        let key = entry.key.get();
        if key == 0 {
            break;
        }
        pairs.push((key, entry.value.get()));
    }
    Ok(pairs)
}

fn parse_files(bytes: &[u8]) -> Result<Vec<CoreFileMapping>, CoreError> {
    let malformed = || invalid("NT_FILE is malformed");
    let (header, rest) = NtFileHeaderRaw::ref_from_prefix(bytes).map_err(|_| malformed())?;
    let count = usize::try_from(header.count.get()).map_err(|_| malformed())?;
    let page_size = header.page_size.get();
    if page_size == 0 {
        return Err(invalid("NT_FILE declares a zero page size"));
    }

    let (entries, names_bytes) =
        <[NtFileEntryRaw]>::ref_from_prefix_with_elems(rest, count).map_err(|_| malformed())?;
    let mut names = names_bytes
        .split_inclusive(|&byte| byte == 0)
        .map(|name| name.strip_suffix(&[0]));
    let mut files = Vec::with_capacity(count);

    for entry in entries {
        let start = entry.start.get();
        let end = entry.end.get();
        let file_offset = entry
            .file_offset_pages
            .get()
            .checked_mul(page_size)
            .ok_or_else(malformed)?;
        if start >= end {
            return Err(invalid(format!("NT_FILE mapping at {start:#x} is empty")));
        }

        let name = names.next().flatten().ok_or_else(malformed)?;
        if name.is_empty() {
            return Err(invalid(format!(
                "NT_FILE mapping at {start:#x} has no path"
            )));
        }

        files.push(CoreFileMapping {
            start,
            end,
            file_offset,
            path: PathBuf::from(OsStr::from_bytes(name)),
        });
    }

    Ok(files)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedHeader {
    Elf,

    Data,

    Unsaved,
}

pub fn saved_header(core: &CoreDump, image: &ImageMappings) -> Result<SavedHeader, CoreError> {
    let mut magic = [0; 4];
    match core.read_saved(image.start(), &mut magic) {
        Ok(()) if magic == ELF_MAGIC => Ok(SavedHeader::Elf),
        Ok(()) => Ok(SavedHeader::Data),
        Err(CoreMemoryError::Unavailable) => Ok(SavedHeader::Unsaved),
        Err(CoreMemoryError::Io(error)) => Err(error.into()),
    }
}

pub fn is_elf(data: &[u8]) -> bool {
    data.starts_with(&ELF_MAGIC)
}

pub fn elf_build_id<'data, R: ReadRef<'data>>(data: R) -> Option<&'data [u8]> {
    let header = elf::FileHeader64::<LittleEndian>::parse(data).ok()?;
    let endian = header.endian().ok()?;
    for segment in header.program_headers(endian, data).ok()? {
        if segment.p_type(endian) != elf::PT_NOTE || segment.p_filesz(endian) > MAX_BUILD_ID_NOTES {
            continue;
        }

        let Ok(notes) = segment.data(endian, data) else {
            continue;
        };

        let Some(notes) = whole_notes(endian, segment.p_align(endian), notes)
            .or_else(|| whole_notes(endian, 4, notes))
        else {
            continue;
        };

        let build_id = notes.into_iter().find(|note| {
            note.name() == elf::ELF_NOTE_GNU
                && note.n_type(endian) == elf::NT_GNU_BUILD_ID
                && !note.desc().is_empty()
        });
        if let Some(build_id) = build_id {
            return Some(build_id.desc());
        }
    }

    None
}

fn whole_notes(
    endian: LittleEndian,
    align: u64,
    data: &[u8],
) -> Option<Vec<Note<'_, elf::FileHeader64<LittleEndian>>>> {
    let mut notes = NoteIterator::new(endian, align, data).ok()?;
    let mut whole = Vec::new();
    while let Some(note) = notes.next().ok()? {
        whole.push(note);
    }

    Some(whole)
}

pub fn recorded_build_id(
    core: &CoreDump,
    image: &ImageMappings,
) -> Result<Option<Vec<u8>>, CoreError> {
    let first = image.first();
    let Some((offset, run)) = core.saved_run(first.start) else {
        return Ok(None);
    };

    let length = run.min(first.end - first.start).min(MAX_RECORDED_HEADER);
    let mut header =
        vec![0; usize::try_from(length).map_err(|_| invalid("the header bound is too large"))?];

    core.source.read_exact_at(&mut header, offset)?;
    Ok(elf_build_id(header.as_slice()).map(<[u8]>::to_vec))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageEvidence {
    BuildId,

    SavedContent { compared: u64 },

    Mismatch(String),

    Unverifiable,
}

#[derive(Debug)]
pub enum ImageVerification {
    Placed {
        image: ImageMappings,
        load_bias: LoadBias,
        evidence: ImageEvidence,

        read_only: Vec<Range<u64>>,
    },

    Unplaced(String),
}

struct FileSegment {
    address: u64,
    file_offset: u64,
    file_size: u64,
    memory_size: u64,
    writable: bool,
    executable: bool,
}

pub fn verify_image(
    core: &CoreDump,
    image: &ImageMappings,
    file: &[u8],
) -> Result<ImageVerification, CoreError> {
    let object = match ElfFile64::<LittleEndian>::parse(file) {
        Ok(object) => object,
        Err(error) => {
            return Ok(ImageVerification::Unplaced(format!(
                "the file is not a 64-bit ELF image: {error}"
            )));
        }
    };

    let endian = LittleEndian;
    let mut segments = Vec::new();
    let mut notes = Vec::new();
    let mut outside = false;

    for header in object.elf_program_headers() {
        let file_offset = header.p_offset(endian);
        let file_size = header.p_filesz(endian);
        if matches!(header.p_type(endian), elf::PT_LOAD | elf::PT_NOTE)
            && file_range(file, file_offset, file_size).is_err()
        {
            outside = true;
            continue;
        }

        match header.p_type(endian) {
            elf::PT_LOAD => segments.push(FileSegment {
                address: header.p_vaddr(endian),
                file_offset,
                file_size,
                memory_size: header.p_memsz(endian),
                writable: header.p_flags(endian) & elf::PF_W != 0,
                executable: header.p_flags(endian) & elf::PF_X != 0,
            }),
            elf::PT_NOTE => notes.push((header.p_vaddr(endian), file_offset, file_size)),
            _ => {}
        }
    }

    let Some(load_bias) = segments
        .iter()
        .find(|segment| segment.file_offset & !(PAGE_SIZE - 1) == 0)
        .and_then(|segment| {
            image
                .start()
                .checked_sub(segment.address & !(PAGE_SIZE - 1))
                .map(LoadBias::new)
        })
    else {
        return Ok(ImageVerification::Unplaced(
            "no loadable segment of the file is placed at the dumped image".to_owned(),
        ));
    };

    let image = &whole_image(core, image, &segments, load_bias);
    let copies = copied_code(image, &segments, load_bias);
    let verified = |evidence| {
        let mut read_only = read_only_ranges(&segments, load_bias);
        read_only.extend(copies.iter().map(|copy| copy.start..copy.end));
        Ok(ImageVerification::Placed {
            image: image.clone(),
            load_bias,
            evidence,
            read_only,
        })
    };

    if outside {
        return verified(ImageEvidence::Mismatch(
            "a segment of the file lies outside it".to_owned(),
        ));
    }

    let placed = ImageMappings {
        path: image.path.clone(),
        mappings: image
            .mappings
            .iter()
            .filter(|mapping| !copies.contains(mapping))
            .cloned()
            .collect(),
    };
    if let Some(detail) = placement_mismatch(&placed, &segments, load_bias) {
        return verified(ImageEvidence::Mismatch(detail));
    }

    if let Some(evidence) = build_id_evidence(core, file, &notes, load_bias)? {
        return verified(evidence);
    }

    let compared = compare_read_only_content(core, image, &segments, file)?;
    let evidence = match compared {
        Err(address) => ImageEvidence::Mismatch(format!(
            "saved read-only bytes differ from the file at {address:#x}"
        )),
        Ok(0) => ImageEvidence::Unverifiable,
        Ok(compared) => ImageEvidence::SavedContent { compared },
    };

    verified(evidence)
}

fn whole_image(
    core: &CoreDump,
    image: &ImageMappings,
    segments: &[FileSegment],
    load_bias: LoadBias,
) -> ImageMappings {
    let extent_end = extent_end(segments, load_bias);
    let mut mappings = image.mappings.clone();
    mappings.extend(
        core.files
            .iter()
            .filter(|mapping| {
                image.start() < mapping.start
                    && mapping.end <= extent_end
                    && strip_deleted(&mapping.path) == image.path
                    && !image.mappings.contains(mapping)
            })
            .cloned(),
    );
    mappings.sort_by_key(|mapping| mapping.start);
    ImageMappings {
        path: image.path.clone(),
        mappings,
    }
}

fn extent_end(segments: &[FileSegment], load_bias: LoadBias) -> u64 {
    segments
        .iter()
        .filter_map(|segment| {
            load_bias
                .load(ImageAddress::new(segment.address))
                .map(VirtualAddress::get)?
                .checked_add(segment.memory_size)?
                .checked_next_multiple_of(PAGE_SIZE)
        })
        .max()
        .unwrap_or(0)
}

/// Mappings of the file's code outside the extent its segments give the image,
/// such as V8's embedded builtins remapped beside its code range. They are
/// copies, not a different layout.
fn copied_code(
    image: &ImageMappings,
    segments: &[FileSegment],
    load_bias: LoadBias,
) -> Vec<CoreFileMapping> {
    let extent_end = extent_end(segments, load_bias);
    let in_code = |mapping: &CoreFileMapping| {
        let length = mapping.end - mapping.start;
        segments.iter().any(|segment| {
            // Mappings are whole pages, so a copy of a segment's last page
            // runs past the segment's end in the file.
            let file_end = segment
                .file_offset
                .checked_add(segment.file_size)
                .and_then(|end| end.checked_next_multiple_of(PAGE_SIZE));
            segment.executable
                && segment.file_offset & !(PAGE_SIZE - 1) <= mapping.file_offset
                && mapping
                    .file_offset
                    .checked_add(length)
                    .zip(file_end)
                    .is_some_and(|(end, file_end)| end <= file_end)
        })
    };

    image
        .mappings
        .iter()
        .filter(|mapping| mapping.end <= image.start() || extent_end <= mapping.start)
        .filter(|mapping| in_code(mapping))
        .cloned()
        .collect()
}

fn read_only_ranges(segments: &[FileSegment], load_bias: LoadBias) -> Vec<Range<u64>> {
    segments
        .iter()
        .filter(|segment| !segment.writable)
        .filter_map(|segment| {
            let start = load_bias
                .load(ImageAddress::new(segment.address))
                .map(VirtualAddress::get)?;
            Some(start..start.checked_add(segment.file_size)?)
        })
        .collect()
}

fn placement_mismatch(
    image: &ImageMappings,
    segments: &[FileSegment],
    load_bias: LoadBias,
) -> Option<String> {
    let page_start = |segment: &FileSegment| {
        load_bias
            .load(ImageAddress::new(segment.address & !(PAGE_SIZE - 1)))
            .map(VirtualAddress::get)
    };

    let page_end = |segment: &FileSegment| {
        load_bias
            .load(ImageAddress::new(segment.address))
            .map(VirtualAddress::get)?
            .checked_add(segment.memory_size)?
            .checked_next_multiple_of(PAGE_SIZE)
    };

    let in_segment = |mapping: &CoreFileMapping| {
        segments.iter().any(|segment| {
            let aligned_offset = segment.file_offset & !(PAGE_SIZE - 1);
            let file_end = segment.file_offset.saturating_add(segment.file_size);
            let delta = mapping.file_offset.wrapping_sub(aligned_offset);
            mapping.file_offset >= aligned_offset
                && mapping.file_offset < file_end
                && page_start(segment).and_then(|start| start.checked_add(delta))
                    == Some(mapping.start)
        })
    };

    let in_gap = |mapping: &CoreFileMapping| {
        let below =
            |segment: &FileSegment| page_end(segment).is_some_and(|end| end <= mapping.start);
        let above =
            |segment: &FileSegment| page_start(segment).is_some_and(|start| mapping.end <= start);
        image.start().checked_add(mapping.file_offset) == Some(mapping.start)
            && segments.iter().any(below)
            && segments.iter().any(above)
            && segments
                .iter()
                .all(|segment| below(segment) || above(segment))
    };

    image
        .mappings
        .iter()
        .find(|mapping| !in_segment(mapping) && !in_gap(mapping))
        .map(|mapping| {
            format!(
                "the file's segment layout does not match the mapping at {:#x}",
                mapping.start
            )
        })
}

fn build_id_evidence(
    core: &CoreDump,
    file: &[u8],
    notes: &[(u64, u64, u64)],
    load_bias: LoadBias,
) -> Result<Option<ImageEvidence>, CoreError> {
    for &(address, file_offset, size) in notes {
        let expected = file_range(file, file_offset, size)?;
        if !note_has_build_id(expected) {
            continue;
        }

        let Some(dumped) = load_bias
            .load(ImageAddress::new(address))
            .map(VirtualAddress::get)
        else {
            continue;
        };

        let mut saved = vec![0; expected.len()];
        match core.read_saved(dumped, &mut saved) {
            Ok(()) if saved == expected => return Ok(Some(ImageEvidence::BuildId)),
            Ok(()) => {
                return Ok(Some(ImageEvidence::Mismatch(
                    "the build-id note differs".to_owned(),
                )));
            }
            Err(CoreMemoryError::Unavailable) => {}
            Err(CoreMemoryError::Io(error)) => return Err(error.into()),
        }
    }

    Ok(None)
}

fn file_range(file: &[u8], offset: u64, size: u64) -> Result<&[u8], CoreError> {
    usize::try_from(offset)
        .ok()
        .zip(usize::try_from(size).ok())
        .and_then(|(start, size)| file.get(start..start.checked_add(size)?))
        .ok_or_else(|| invalid("a module segment lies outside its file"))
}

fn note_has_build_id(notes: &[u8]) -> bool {
    let Ok(mut iterator) =
        NoteIterator::<elf::FileHeader64<LittleEndian>>::new(LittleEndian, 4, notes)
    else {
        return false;
    };

    while let Ok(Some(note)) = iterator.next() {
        if note.name() == elf::ELF_NOTE_GNU && note.n_type(LittleEndian) == elf::NT_GNU_BUILD_ID {
            return true;
        }
    }

    false
}

fn compare_read_only_content(
    core: &CoreDump,
    image: &ImageMappings,
    segments: &[FileSegment],
    file: &[u8],
) -> Result<Result<u64, u64>, CoreError> {
    let mut compared = 0_u64;

    for mapping in &image.mappings {
        for (saved_start, saved_end) in core.saved_ranges() {
            let start = saved_start.max(mapping.start);
            let end = saved_end.min(mapping.end);
            if start >= end {
                continue;
            }

            for segment in segments.iter().filter(|segment| !segment.writable) {
                let mapped_offset = mapping.file_offset.saturating_add(start - mapping.start);
                let mapped_end = mapped_offset.saturating_add(end - start);
                let offset = mapped_offset.max(segment.file_offset);
                let offset_end =
                    mapped_end.min(segment.file_offset.saturating_add(segment.file_size));
                let mut current = offset;
                while current < offset_end {
                    let count = (offset_end - current).min(CONTENT_COMPARE_CHUNK);
                    let expected = file_range(file, current, count)?;
                    let address = mapping.start + (current - mapping.file_offset);
                    let mut saved = vec![0; expected.len()];
                    match core.read_saved(address, &mut saved) {
                        Ok(()) => {}
                        Err(CoreMemoryError::Unavailable) => {
                            return Err(invalid("saved core memory disappeared during comparison"));
                        }
                        Err(CoreMemoryError::Io(error)) => return Err(error.into()),
                    }

                    if let Some(index) = saved
                        .iter()
                        .zip(expected)
                        .position(|(left, right)| left != right)
                    {
                        return Ok(Err(address + index as u64));
                    }

                    compared += count;
                    current += count;
                }
            }
        }
    }

    Ok(Ok(compared))
}

pub fn fuzz(data: &[u8]) {
    let Ok(core) = CoreDump::from_bytes(data.into()) else {
        return;
    };

    let images = image_mappings(&core.files);
    let data: Arc<[u8]> = Arc::from(data);
    let mut backings = Vec::new();
    let _ = elf_build_id(data.as_ref());

    for image in &images {
        let _ = saved_header(&core, image);
        let _ = recorded_build_id(&core, image);
        if let Ok(ImageVerification::Placed {
            image, read_only, ..
        }) = verify_image(&core, image, &data)
        {
            backings.extend(FileBacking::for_image(&image, &data, &read_only));
        }
    }

    let addresses = core
        .segments
        .iter()
        .flat_map(|segment| {
            [
                segment.start,
                segment.end.saturating_sub(1),
                segment.start + segment.saved,
                segment.start.saturating_add(segment.recorded),
            ]
        })
        .chain(core.files.iter().map(|file| file.start))
        .collect::<Vec<_>>();

    for start in addresses
        .iter()
        .copied()
        .chain(core.auxv_value(super::vdso::AT_SYSINFO_EHDR))
    {
        let _ = super::vdso::read_memory_image(start, u64::MAX, |address, buffer| {
            core.read_saved(address, buffer).is_ok()
        });
    }

    let memory = CoreMemory::new(Arc::new(core), backings);
    for address in addresses {
        let mut buffer = [0; 64];
        let _ = memory.read(address.saturating_sub(8), &mut buffer);
    }
}

#[cfg(test)]
const PRSTATUS_SIGNAL_OFFSET: usize = std::mem::offset_of!(PrstatusHeaderRaw, cursig);
#[cfg(test)]
const PRSTATUS_PID_OFFSET: usize = std::mem::offset_of!(PrstatusHeaderRaw, pid);
#[cfg(test)]
const PRSTATUS_REGISTERS_OFFSET: usize = std::mem::offset_of!(PrstatusX86_64Raw, regs);
#[cfg(test)]
const PRPSINFO_PID_OFFSET: usize = std::mem::offset_of!(PrpsinfoRaw, pid);
#[cfg(test)]
const PRPSINFO_NAME: Range<usize> =
    std::mem::offset_of!(PrpsinfoRaw, name)..(std::mem::offset_of!(PrpsinfoRaw, name) + 16);
#[cfg(test)]
const PRPSINFO_ARGUMENTS: Range<usize> = std::mem::offset_of!(PrpsinfoRaw, arguments)
    ..(std::mem::offset_of!(PrpsinfoRaw, arguments) + 80);

#[cfg(test)]
mod tests;
