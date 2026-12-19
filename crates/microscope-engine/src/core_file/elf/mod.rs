use std::ffi::OsStr;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;
use std::sync::Arc;

use object::elf;
use object::read::elf::{ElfFile64, FileHeader as _, Note, NoteIterator, ProgramHeader as _};
use object::{LittleEndian, ReadRef};

use crate::arch::aarch64;
use crate::arch::x86_64::{
    ELF_MACHINE, FLOATING_REGISTERS_SIZE, GENERAL_REGISTER_COUNT, PRSTATUS_SIZE,
};
use crate::arch::{FloatingRegisters, Registers};
use crate::{ImageAddress, LoadBias, VirtualAddress};

use super::model::strip_deleted;
pub(crate) use super::model::{
    CoreDump, CoreError, CoreFileMapping, CoreMemory, CoreMemoryError, CoreProcess, CoreSegment,
    CoreSignal, CoreThread, FileBacking, ImageMappings, ParsedCore, image_mappings, invalid,
};

const AARCH64_PRSTATUS_SIZE: usize = 392;
const AARCH64_PRFPREG_SIZE: usize = 528;
const NT_ARM_TLS: u32 = 0x401;

const PRSTATUS_SIGNAL_OFFSET: usize = 12;
const PRSTATUS_PID_OFFSET: usize = 32;
const PRSTATUS_REGISTERS_OFFSET: usize = 112;
const PRPSINFO_SIZE: usize = 136;
const PRPSINFO_PID_OFFSET: usize = 24;
const PRPSINFO_NAME: std::ops::Range<usize> = 40..56;
const PRPSINFO_ARGUMENTS: std::ops::Range<usize> = 56..136;
const SIGINFO_SIZE: usize = 128;

const AUXV_ENTRY_SIZE: usize = 16;
const FILE_ENTRY_SIZE: usize = 24;

const MAX_NOTE_BYTES: u64 = 256 * 1024 * 1024;
const PAGE_SIZE: u64 = 4096;
const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
const CONTENT_COMPARE_CHUNK: u64 = 64 * 1024;

const MAX_BUILD_ID_NOTES: u64 = 64 * 1024;

const MAX_RECORDED_HEADER: u64 = 64 * 1024;

pub(crate) const AT_PHDR: u64 = 3;

pub(crate) const AT_ENTRY: u64 = 9;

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
            elf::PT_LOAD => {
                let start = program_header.p_vaddr(endian);
                let memory_size = program_header.p_memsz(endian);
                let file_size = program_header.p_filesz(endian);
                let file_offset = program_header.p_offset(endian);
                if file_size > memory_size {
                    return Err(invalid(format!(
                        "load segment at {start:#x} saves more bytes than it maps"
                    )));
                }

                if memory_size == 0 {
                    continue;
                }

                let end = start
                    .checked_add(memory_size)
                    .ok_or_else(|| invalid(format!("load segment at {start:#x} overflows")))?;
                file_offset
                    .checked_add(file_size)
                    .ok_or_else(|| invalid(format!("load segment at {start:#x} overflows")))?;

                let saved = file_size.min(len.saturating_sub(file_offset));
                segments.push(CoreSegment {
                    start,
                    end,
                    file_offset,
                    recorded: file_size,
                    saved,
                    flags: program_header.p_flags(endian),
                });
            }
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

    segments.sort_by_key(|segment| segment.start);
    if let Some((first, second)) = segments
        .iter()
        .zip(segments.iter().skip(1))
        .find(|(first, second)| first.end > second.start)
    {
        return Err(invalid(format!(
            "load segments at {:#x} and {:#x} overlap",
            first.start, second.start
        )));
    }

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
                let tls_ptr = u64_at(note.desc(), 0).map_err(|_| {
                    invalid(format!(
                        "NT_ARM_TLS has {} bytes; expected 8",
                        note.desc().len()
                    ))
                })?;
                if note.desc().len() != 8 {
                    return Err(invalid(format!(
                        "NT_ARM_TLS has {} bytes; expected 8",
                        note.desc().len()
                    )));
                }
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

fn bytes_at<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N], CoreError> {
    bytes
        .get(offset..)
        .and_then(<[u8]>::first_chunk::<N>)
        .copied()
        .ok_or_else(|| invalid("a core note field lies past the end of its note"))
}

fn u16_at(bytes: &[u8], offset: usize) -> Result<u16, CoreError> {
    Ok(u16::from_le_bytes(bytes_at(bytes, offset)?))
}

fn i32_at(bytes: &[u8], offset: usize) -> Result<i32, CoreError> {
    Ok(i32::from_le_bytes(bytes_at(bytes, offset)?))
}

fn u64_at(bytes: &[u8], offset: usize) -> Result<u64, CoreError> {
    Ok(u64::from_le_bytes(bytes_at(bytes, offset)?))
}

fn c_string(bytes: &[u8]) -> Arc<str> {
    let text = bytes.split(|&byte| byte == 0).next().unwrap_or(bytes);
    String::from_utf8_lossy(text).into()
}

fn parse_prstatus(bytes: &[u8]) -> Result<CoreThread, CoreError> {
    if bytes.len() != PRSTATUS_SIZE {
        return Err(invalid(format!(
            "NT_PRSTATUS has {} bytes; expected {PRSTATUS_SIZE}",
            bytes.len()
        )));
    }

    let tid = u32::try_from(i32_at(bytes, PRSTATUS_PID_OFFSET)?)
        .ok()
        .filter(|tid| *tid != 0)
        .ok_or_else(|| invalid("NT_PRSTATUS names an invalid thread identifier"))?;
    let mut values = [0_u64; GENERAL_REGISTER_COUNT];
    for (index, value) in values.iter_mut().enumerate() {
        *value = u64_at(bytes, PRSTATUS_REGISTERS_OFFSET + index * 8)?;
    }

    Ok(CoreThread {
        tid: u64::from(tid),
        name: None,
        current_signal: u16_at(bytes, PRSTATUS_SIGNAL_OFFSET)?,
        registers: Registers::from_general_registers(values),
        fxsave: None,
        xstate: None,
        signal: None,
    })
}

fn parse_prstatus_aarch64(bytes: &[u8]) -> Result<CoreThread, CoreError> {
    if bytes.len() != AARCH64_PRSTATUS_SIZE {
        return Err(invalid(format!(
            "NT_PRSTATUS has {} bytes; expected {AARCH64_PRSTATUS_SIZE}",
            bytes.len()
        )));
    }

    let tid = u32::try_from(i32_at(bytes, PRSTATUS_PID_OFFSET)?)
        .ok()
        .filter(|tid| *tid != 0)
        .ok_or_else(|| invalid("NT_PRSTATUS names an invalid thread identifier"))?;
    let mut x = [0_u64; 29];
    for (index, slot) in x.iter_mut().enumerate() {
        *slot = u64_at(bytes, PRSTATUS_REGISTERS_OFFSET + index * 8)?;
    }
    let fp = u64_at(bytes, PRSTATUS_REGISTERS_OFFSET + 29 * 8)?;
    let lr = u64_at(bytes, PRSTATUS_REGISTERS_OFFSET + 30 * 8)?;
    let sp = u64_at(bytes, PRSTATUS_REGISTERS_OFFSET + 31 * 8)?;
    let pc = u64_at(bytes, PRSTATUS_REGISTERS_OFFSET + 32 * 8)?;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "Linux user_pt_regs pstate low 32 bits match NZCV/CPSR"
    )]
    let cpsr = u64_at(bytes, PRSTATUS_REGISTERS_OFFSET + 33 * 8)? as u32;

    Ok(CoreThread {
        tid: u64::from(tid),
        name: None,
        current_signal: u16_at(bytes, PRSTATUS_SIGNAL_OFFSET)?,
        registers: Registers::Aarch64(aarch64::Registers {
            x,
            fp,
            lr,
            sp,
            pc,
            cpsr,
            tpidrro: 0,
        }),
        fxsave: None,
        xstate: None,
        signal: None,
    })
}

fn parse_prfpreg_aarch64(bytes: &[u8]) -> Result<FloatingRegisters, CoreError> {
    if bytes.len() != AARCH64_PRFPREG_SIZE {
        return Err(invalid(format!(
            "NT_FPREGSET has {} bytes; expected {AARCH64_PRFPREG_SIZE}",
            bytes.len()
        )));
    }
    let mut v = [[0_u8; 16]; 32];
    for (index, slot) in v.iter_mut().enumerate() {
        *slot = bytes_at(bytes, index * 16)?;
    }
    let status_reg = u32::from_le_bytes(bytes_at(bytes, 512)?);
    let control_reg = u32::from_le_bytes(bytes_at(bytes, 516)?);
    Ok(FloatingRegisters::Aarch64(aarch64::FloatingRegisters {
        v,
        fpsr: status_reg,
        fpcr: control_reg,
    }))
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
    if bytes.len() != PRPSINFO_SIZE {
        return Err(invalid(format!(
            "NT_PRPSINFO has {} bytes; expected {PRPSINFO_SIZE}",
            bytes.len()
        )));
    }

    let pid = u32::try_from(i32_at(bytes, PRPSINFO_PID_OFFSET)?)
        .ok()
        .filter(|pid| *pid != 0)
        .ok_or_else(|| invalid("NT_PRPSINFO names an invalid process identifier"))?;
    let field = |range| {
        bytes
            .get(range)
            .map(c_string)
            .ok_or_else(|| invalid("NT_PRPSINFO is malformed"))
    };
    Ok(CoreProcess {
        pid,
        name: field(PRPSINFO_NAME)?,
        arguments: field(PRPSINFO_ARGUMENTS)?.trim_end().into(),
    })
}

fn parse_auxv(bytes: &[u8]) -> Result<Vec<(u64, u64)>, CoreError> {
    let (entries, remainder) = bytes.as_chunks::<AUXV_ENTRY_SIZE>();
    if !remainder.is_empty() {
        return Err(invalid("NT_AUXV is not a whole number of entries"));
    }

    let mut pairs = Vec::with_capacity(entries.len());
    for entry in entries {
        let key = u64_at(entry, 0)?;
        if key == 0 {
            break;
        }

        pairs.push((key, u64_at(entry, 8)?));
    }

    Ok(pairs)
}

fn parse_files(bytes: &[u8]) -> Result<Vec<CoreFileMapping>, CoreError> {
    let malformed = || invalid("NT_FILE is malformed");
    if bytes.len() < 16 {
        return Err(malformed());
    }

    let count = usize::try_from(u64_at(bytes, 0)?).map_err(|_| malformed())?;
    let page_size = u64_at(bytes, 8)?;
    if page_size == 0 {
        return Err(invalid("NT_FILE declares a zero page size"));
    }

    let names_start = count
        .checked_mul(FILE_ENTRY_SIZE)
        .and_then(|size| size.checked_add(16))
        .filter(|end| *end <= bytes.len())
        .ok_or_else(malformed)?;

    let mut names = bytes
        .get(names_start..)
        .ok_or_else(malformed)?
        .split_inclusive(|&byte| byte == 0)
        .map(|name| name.strip_suffix(&[0]));
    let mut files = Vec::with_capacity(count);

    for index in 0..count {
        let entry = 16 + index * FILE_ENTRY_SIZE;
        let start = u64_at(bytes, entry)?;
        let end = u64_at(bytes, entry + 8)?;
        let file_offset = u64_at(bytes, entry + 16)?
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
pub(crate) enum SavedHeader {
    Elf,

    Data,

    Unsaved,
}

pub(crate) fn saved_header(
    core: &CoreDump,
    image: &ImageMappings,
) -> Result<SavedHeader, CoreError> {
    let mut magic = [0; 4];
    match core.read_saved(image.start(), &mut magic) {
        Ok(()) if magic == ELF_MAGIC => Ok(SavedHeader::Elf),
        Ok(()) => Ok(SavedHeader::Data),
        Err(CoreMemoryError::Unavailable) => Ok(SavedHeader::Unsaved),
        Err(CoreMemoryError::Io(error)) => Err(error.into()),
    }
}

pub(crate) fn is_elf(data: &[u8]) -> bool {
    data.starts_with(&ELF_MAGIC)
}

pub(crate) fn elf_build_id<'data, R: ReadRef<'data>>(data: R) -> Option<&'data [u8]> {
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

pub(crate) fn recorded_build_id(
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
pub(crate) enum ImageEvidence {
    BuildId,

    SavedContent { compared: u64 },

    Mismatch(String),

    Unverifiable,
}

#[derive(Debug)]
pub(crate) enum ImageVerification {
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

pub(crate) fn verify_image(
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

pub(crate) fn fuzz(data: &[u8]) {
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
mod tests;
