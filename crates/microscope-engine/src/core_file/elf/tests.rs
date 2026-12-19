use super::*;
use crate::core_file::model::CoreBytes;
use crate::target::events::{SI_KERNEL, SI_SIGIO, SI_TIMER, SI_TKILL, SI_USER};
use crate::target::signals::Signal;

const CORE: &[u8] = b"CORE";
const ELF_HEADER_SIZE: usize = 64;
const PROGRAM_HEADER_SIZE: usize = 56;

struct Note {
    owner: &'static [u8],
    kind: u32,
    descriptor: Vec<u8>,
}

fn note(kind: u32, descriptor: Vec<u8>) -> Note {
    Note {
        owner: CORE,
        kind,
        descriptor,
    }
}

struct Load {
    address: u64,
    memory: u64,
    saved: Vec<u8>,
}

fn put(bytes: &mut [u8], offset: usize, value: &[u8]) {
    bytes[offset..offset + value.len()].copy_from_slice(value);
}

fn align4(bytes: &mut Vec<u8>) {
    bytes.resize(bytes.len().next_multiple_of(4), 0);
}

fn core_bytes(notes: &[Note], loads: &[Load]) -> Vec<u8> {
    core_bytes_for_machine(elf::EM_X86_64, notes, loads)
}

fn core_bytes_for_machine(machine: u16, notes: &[Note], loads: &[Load]) -> Vec<u8> {
    let mut note_bytes = Vec::new();
    for note in notes {
        let name_size = u32::try_from(note.owner.len() + 1).unwrap();
        note_bytes.extend_from_slice(&name_size.to_le_bytes());
        note_bytes.extend_from_slice(&u32::try_from(note.descriptor.len()).unwrap().to_le_bytes());
        note_bytes.extend_from_slice(&note.kind.to_le_bytes());
        note_bytes.extend_from_slice(note.owner);
        note_bytes.push(0);
        align4(&mut note_bytes);
        note_bytes.extend_from_slice(&note.descriptor);
        align4(&mut note_bytes);
    }

    let headers = 1 + loads.len();
    let notes_offset = ELF_HEADER_SIZE + headers * PROGRAM_HEADER_SIZE;
    let mut bytes = vec![0; notes_offset];
    put(&mut bytes, 0, b"\x7fELF\x02\x01\x01");
    put(&mut bytes, 16, &elf::ET_CORE.to_le_bytes());
    put(&mut bytes, 18, &machine.to_le_bytes());
    put(&mut bytes, 20, &1_u32.to_le_bytes());
    put(&mut bytes, 32, &(ELF_HEADER_SIZE as u64).to_le_bytes());
    put(
        &mut bytes,
        52,
        &u16::try_from(ELF_HEADER_SIZE).unwrap().to_le_bytes(),
    );
    put(
        &mut bytes,
        54,
        &u16::try_from(PROGRAM_HEADER_SIZE).unwrap().to_le_bytes(),
    );
    put(
        &mut bytes,
        56,
        &u16::try_from(headers).unwrap().to_le_bytes(),
    );
    let mut program_header =
        |index: usize, kind: u32, offset: u64, address: u64, saved: u64, memory: u64| {
            let base = ELF_HEADER_SIZE + index * PROGRAM_HEADER_SIZE;
            put(&mut bytes, base, &kind.to_le_bytes());
            put(&mut bytes, base + 8, &offset.to_le_bytes());
            put(&mut bytes, base + 16, &address.to_le_bytes());
            put(&mut bytes, base + 32, &saved.to_le_bytes());
            put(&mut bytes, base + 40, &memory.to_le_bytes());
            put(&mut bytes, base + 48, &4_u64.to_le_bytes());
        };
    program_header(
        0,
        elf::PT_NOTE,
        notes_offset as u64,
        0,
        note_bytes.len() as u64,
        0,
    );
    let mut data_offset = (notes_offset + note_bytes.len()) as u64;
    for (index, load) in loads.iter().enumerate() {
        let saved = load.saved.len() as u64;
        program_header(
            index + 1,
            elf::PT_LOAD,
            data_offset,
            load.address,
            saved,
            load.memory,
        );
        data_offset += saved;
    }

    bytes.extend_from_slice(&note_bytes);
    for load in loads {
        bytes.extend_from_slice(&load.saved);
    }

    bytes
}

fn prstatus(tid: i32, signal: u16, rip: u64) -> Vec<u8> {
    let mut bytes = vec![0; PRSTATUS_SIZE];
    put(&mut bytes, PRSTATUS_SIGNAL_OFFSET, &signal.to_le_bytes());
    put(&mut bytes, PRSTATUS_PID_OFFSET, &tid.to_le_bytes());
    put(
        &mut bytes,
        PRSTATUS_REGISTERS_OFFSET + 16 * 8,
        &rip.to_le_bytes(),
    );
    bytes
}

fn prpsinfo(pid: i32, name: &[u8], arguments: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0; PRPSINFO_SIZE];
    put(&mut bytes, PRPSINFO_PID_OFFSET, &pid.to_le_bytes());
    put(&mut bytes, PRPSINFO_NAME.start, name);
    put(&mut bytes, PRPSINFO_ARGUMENTS.start, arguments);
    bytes
}

fn siginfo(number: i32, code: i32, address: u64) -> Vec<u8> {
    let mut bytes = vec![0; SIGINFO_SIZE];
    put(&mut bytes, 0, &number.to_le_bytes());
    put(&mut bytes, 8, &code.to_le_bytes());
    put(&mut bytes, 16, &address.to_le_bytes());
    bytes
}

#[test]
fn siginfo_fields_follow_the_layout_their_code_selects() {
    let parse = |number, code| {
        let signal = parse_siginfo(&siginfo(number, code, 0x1234)).expect("valid siginfo");
        (signal.fault_address, signal.sender)
    };

    let segv_maperr = 1;

    assert_eq!(
        parse(Signal::SIGSEGV.number(), segv_maperr),
        (Some(0x1234), None)
    );
    assert_eq!(parse(Signal::SIGSEGV.number(), SI_KERNEL), (None, None));
    assert_eq!(
        parse(Signal::SIGABRT.number(), SI_TKILL),
        (None, Some(0x1234))
    );
    assert_eq!(
        parse(Signal::SIGTERM.number(), SI_USER),
        (None, Some(0x1234))
    );

    assert_eq!(parse(Signal::SIGALRM.number(), SI_TIMER), (None, None));
    assert_eq!(parse(29, SI_SIGIO), (None, None));
}

fn fxsave(marker: u8) -> Vec<u8> {
    vec![marker; FLOATING_REGISTERS_SIZE]
}

fn auxv(entries: &[(u64, u64)]) -> Vec<u8> {
    entries
        .iter()
        .chain([&(0, 0)])
        .flat_map(|(key, value)| key.to_le_bytes().into_iter().chain(value.to_le_bytes()))
        .collect()
}

fn file_note(page_size: u64, mappings: &[(u64, u64, u64, &str)]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&(mappings.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&page_size.to_le_bytes());
    for &(start, end, offset, _) in mappings {
        for value in [start, end, offset / page_size] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
    }

    for &(.., path) in mappings {
        bytes.extend_from_slice(path.as_bytes());
        bytes.push(0);
    }

    bytes
}

fn parse_bytes(bytes: Vec<u8>) -> Result<CoreDump, CoreError> {
    CoreDump::from_bytes(bytes.into())
}

fn rejection(bytes: Vec<u8>) -> String {
    match parse_bytes(bytes) {
        Err(CoreError::Invalid(message)) => message,
        Err(CoreError::Io(error)) => panic!("unexpected I/O error: {error}"),
        Ok(_) => panic!("malformed core was accepted"),
    }
}

const MAPPINGS: &[(u64, u64, u64, &str)] = &[
    (0x40_0000, 0x40_1000, 0, "/bin/app"),
    (0x40_1000, 0x40_3000, 0x1000, "/bin/app"),
    (0x7f00_0000, 0x7f00_1000, 0, "/lib/libc.so.6 (deleted)"),
];

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "both producer orders are written side by side and checked identically"
)]
fn thread_state_follows_its_own_prstatus_in_kernel_and_gdb_note_orders() {
    let kernel = core_bytes(
        &[
            note(elf::NT_PRSTATUS, prstatus(10, 11, 0x40_1234)),
            note(elf::NT_PRPSINFO, prpsinfo(10, b"app", b"/bin/app --flag ")),
            note(elf::NT_SIGINFO, siginfo(11, 1, 0x1)),
            note(
                elf::NT_AUXV,
                auxv(&[(AT_PHDR, 0x40_0040), (AT_ENTRY, 0x40_1000)]),
            ),
            note(elf::NT_FILE, file_note(PAGE_SIZE, MAPPINGS)),
            note(elf::NT_PRFPREG, fxsave(1)),
            Note {
                owner: b"LINUX",
                kind: 0x202,
                descriptor: vec![0xff; 64],
            },
            note(elf::NT_PRSTATUS, prstatus(11, 11, 0x40_2000)),
            note(elf::NT_PRFPREG, fxsave(2)),
        ],
        &[],
    );
    let gdb = core_bytes(
        &[
            note(elf::NT_PRPSINFO, prpsinfo(10, b"app", b"/bin/app --flag ")),
            note(elf::NT_PRSTATUS, prstatus(10, 11, 0x40_1234)),
            note(elf::NT_PRFPREG, fxsave(1)),
            note(elf::NT_SIGINFO, siginfo(11, 1, 0x1)),
            note(elf::NT_PRSTATUS, prstatus(11, 11, 0x40_2000)),
            note(elf::NT_PRFPREG, fxsave(2)),
            note(
                elf::NT_AUXV,
                auxv(&[(AT_PHDR, 0x40_0040), (AT_ENTRY, 0x40_1000)]),
            ),
            note(elf::NT_FILE, file_note(1, MAPPINGS)),
        ],
        &[],
    );

    for (producer, bytes) in [("kernel", kernel), ("gdb", gdb)] {
        let core = parse_bytes(bytes).unwrap_or_else(|error| panic!("{producer}: {error}"));
        assert_eq!(
            core.process,
            CoreProcess {
                pid: 10,
                name: "app".into(),
                arguments: "/bin/app --flag".into(),
            },
            "{producer}"
        );
        assert_eq!(
            core.threads
                .iter()
                .map(|thread| thread.tid)
                .collect::<Vec<_>>(),
            [10, 11],
            "{producer}: the dumping thread stays first"
        );
        let [first, second] = core.threads.as_slice() else {
            unreachable!()
        };

        assert_eq!(
            (
                first.registers.program_counter().get(),
                second.registers.program_counter().get()
            ),
            (0x40_1234, 0x40_2000)
        );
        assert_eq!(
            first.fxsave.as_deref().map(|bytes| bytes[0]),
            Some(1),
            "{producer}"
        );
        assert_eq!(
            second.fxsave.as_deref().map(|bytes| bytes[0]),
            Some(2),
            "{producer}"
        );
        assert_eq!(
            first.signal,
            Some(CoreSignal {
                number: 11,
                code: 1,
                fault_address: Some(0x1),
                sender: None,
            }),
            "{producer}"
        );
        assert_eq!(second.signal, None, "{producer}");
        assert_eq!(core.auxv_value(AT_ENTRY), Some(0x40_1000));
        assert_eq!(core.auxv_value(AT_PHDR), Some(0x40_0040));
        assert_eq!(core.files[1].file_offset, 0x1000, "{producer}");
        assert_eq!(
            image_mappings(&core.files),
            [
                ImageMappings {
                    path: "/bin/app".into(),
                    mappings: core.files[..2].to_vec(),
                },
                ImageMappings {
                    path: "/lib/libc.so.6".into(),
                    mappings: core.files[2..].to_vec(),
                },
            ],
            "{producer}"
        );
    }
}

fn minimal_notes() -> Vec<Note> {
    vec![
        note(elf::NT_PRPSINFO, prpsinfo(10, b"app", b"app")),
        note(elf::NT_PRSTATUS, prstatus(10, 0, 0)),
    ]
}

fn with_notes(extra: Vec<Note>) -> Vec<u8> {
    let mut notes = minimal_notes();
    notes.extend(extra);
    core_bytes(&notes, &[])
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one table names every rejected malformation and its reason"
)]
fn malformed_metadata_is_rejected_with_its_reason() {
    let header_edit = |offset: usize, value: &[u8]| {
        let mut bytes = core_bytes(&minimal_notes(), &[]);
        put(&mut bytes, offset, value);
        bytes
    };

    let load = |address, memory, saved: usize| Load {
        address,
        memory,
        saved: vec![0; saved],
    };

    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        (
            "executable",
            header_edit(16, &elf::ET_EXEC.to_le_bytes()),
            "not a core dump",
        ),
        (
            "machine",
            header_edit(18, &elf::EM_RISCV.to_le_bytes()),
            "only x86-64 and AArch64",
        ),
        ("big endian", header_edit(5, &[2]), "little-endian"),
        ("32-bit", header_edit(4, &[1]), "not a 64-bit ELF file"),
        (
            "no process",
            core_bytes(&minimal_notes()[1..], &[]),
            "no NT_PRPSINFO",
        ),
        (
            "no threads",
            core_bytes(&minimal_notes()[..1], &[]),
            "no NT_PRSTATUS",
        ),
        (
            "short prstatus",
            with_notes(vec![note(elf::NT_PRSTATUS, vec![0; 335])]),
            "335 bytes",
        ),
        (
            "zero thread",
            with_notes(vec![note(elf::NT_PRSTATUS, prstatus(0, 0, 0))]),
            "invalid thread",
        ),
        (
            "duplicate thread",
            with_notes(vec![note(elf::NT_PRSTATUS, prstatus(10, 0, 0))]),
            "described twice",
        ),
        (
            "duplicate process",
            with_notes(vec![note(elf::NT_PRPSINFO, prpsinfo(10, b"", b""))]),
            "two NT_PRPSINFO",
        ),
        (
            "orphan registers",
            core_bytes(
                &[
                    note(elf::NT_PRFPREG, fxsave(0)),
                    note(elf::NT_PRPSINFO, prpsinfo(1, b"", b"")),
                    note(elf::NT_PRSTATUS, prstatus(1, 0, 0)),
                ],
                &[],
            ),
            "precedes every NT_PRSTATUS",
        ),
        (
            "double registers",
            with_notes(vec![
                note(elf::NT_PRFPREG, fxsave(0)),
                note(elf::NT_PRFPREG, fxsave(0)),
            ]),
            "two NT_FPREGSET",
        ),
        (
            "short registers",
            with_notes(vec![note(elf::NT_PRFPREG, vec![0; 100])]),
            "expected 512",
        ),
        (
            "double signal",
            with_notes(vec![
                note(elf::NT_SIGINFO, siginfo(6, -6, 0)),
                note(elf::NT_SIGINFO, siginfo(6, -6, 0)),
            ]),
            "two NT_SIGINFO",
        ),
        (
            "partial auxv",
            with_notes(vec![note(elf::NT_AUXV, vec![0; 20])]),
            "whole number",
        ),
        (
            "zero page",
            with_notes(vec![note(
                elf::NT_FILE,
                file_note(1, &[])
                    .into_iter()
                    .enumerate()
                    .map(|(index, byte)| if index == 8 { 0 } else { byte })
                    .collect(),
            )]),
            "zero page size",
        ),
        (
            "empty mapping",
            with_notes(vec![note(
                elf::NT_FILE,
                file_note(1, &[(0x2000, 0x2000, 0, "/a")]),
            )]),
            "is empty",
        ),
        (
            "unnamed mapping",
            with_notes(vec![note(
                elf::NT_FILE,
                file_note(1, &[(0x1000, 0x2000, 0, "")]),
            )]),
            "has no path",
        ),
        (
            "missing names",
            with_notes(vec![note(
                elf::NT_FILE,
                file_note(1, &[(0x1000, 0x2000, 0, "/a")])[..40].to_vec(),
            )]),
            "NT_FILE is malformed",
        ),
        (
            "huge count",
            with_notes(vec![note(
                elf::NT_FILE,
                [u64::MAX.to_le_bytes(), 1_u64.to_le_bytes()].concat(),
            )]),
            "NT_FILE is malformed",
        ),
        (
            "overflowing offset",
            with_notes(vec![note(
                elf::NT_FILE,
                file_note(1 << 40, &[(0x1000, 0x2000, 1 << 40, "/a")])
                    .into_iter()
                    .enumerate()
                    .map(|(index, byte)| {
                        if (32..40).contains(&index) {
                            0xff
                        } else {
                            byte
                        }
                    })
                    .collect(),
            )]),
            "NT_FILE is malformed",
        ),
        (
            "overlap",
            core_bytes(
                &minimal_notes(),
                &[load(0x1000, 0x2000, 0), load(0x2000, 0x1000, 0)],
            ),
            "overlap",
        ),
        (
            "oversaved",
            core_bytes(&minimal_notes(), &[load(0x1000, 0x10, 0x20)]),
            "saves more bytes",
        ),
        (
            "wrapping",
            core_bytes(&minimal_notes(), &[load(u64::MAX - 0xfff, 0x2000, 0)]),
            "overflows",
        ),
    ];

    for (name, bytes, expected) in cases {
        let message = rejection(bytes);
        assert!(
            message.contains(expected),
            "{name}: {message:?} lacks {expected:?}"
        );
    }

    let mut truncated = core_bytes(&minimal_notes(), &[]);
    truncated.truncate(truncated.len() - 8);
    assert!(rejection(truncated).contains("note segment is malformed"));
}

fn page(marker: u8) -> Vec<u8> {
    vec![marker; usize::try_from(PAGE_SIZE).unwrap()]
}

#[test]
fn parsing_keeps_only_the_saved_bytes_a_file_holds() {
    let mut bytes = core_bytes(
        &minimal_notes(),
        &[
            Load {
                address: 0x10000,
                memory: 0x2000,
                saved: page(0xa1),
            },
            Load {
                address: 0x20000,
                memory: 0x1000,
                saved: page(0xc3),
            },
        ],
    );
    bytes.truncate(bytes.len() - 0x800);
    let core = parse_bytes(bytes).unwrap();
    let read = |address: u64| {
        let mut word = [0; 4];
        core.read_saved(address, &mut word).map(|()| word)
    };

    assert_eq!(read(0x10ffc).unwrap(), [0xa1; 4], "a saved page");
    assert!(
        matches!(read(0x11000), Err(CoreMemoryError::Unavailable)),
        "an omitted page"
    );
    assert_eq!(
        read(0x207fc).unwrap(),
        [0xc3; 4],
        "the prefix before the cut"
    );
    assert!(
        matches!(read(0x207fe), Err(CoreMemoryError::Unavailable)),
        "across the cut"
    );
    assert!(
        matches!(read(0x20800), Err(CoreMemoryError::Unavailable)),
        "past the cut"
    );
}

fn image_header(note_offset: usize, build_id: &[u8]) -> Vec<u8> {
    let note_size = 16 + build_id.len();
    let mut bytes = page(0);
    bytes.resize(bytes.len().max(note_offset + note_size), 0);
    put(&mut bytes, 0, b"\x7fELF\x02\x01\x01");
    put(&mut bytes, 16, &elf::ET_DYN.to_le_bytes());
    put(&mut bytes, 18, &elf::EM_X86_64.to_le_bytes());
    put(&mut bytes, 20, &1_u32.to_le_bytes());
    put(&mut bytes, 32, &(ELF_HEADER_SIZE as u64).to_le_bytes());
    put(
        &mut bytes,
        52,
        &u16::try_from(ELF_HEADER_SIZE).unwrap().to_le_bytes(),
    );
    put(
        &mut bytes,
        54,
        &u16::try_from(PROGRAM_HEADER_SIZE).unwrap().to_le_bytes(),
    );
    put(&mut bytes, 56, &1_u16.to_le_bytes());
    let header = ELF_HEADER_SIZE;
    put(&mut bytes, header, &elf::PT_NOTE.to_le_bytes());
    put(&mut bytes, header + 8, &(note_offset as u64).to_le_bytes());
    put(&mut bytes, header + 32, &(note_size as u64).to_le_bytes());
    put(&mut bytes, header + 48, &4_u64.to_le_bytes());
    put(&mut bytes, note_offset, &4_u32.to_le_bytes());
    put(
        &mut bytes,
        note_offset + 4,
        &u32::try_from(build_id.len()).unwrap().to_le_bytes(),
    );
    put(
        &mut bytes,
        note_offset + 8,
        &elf::NT_GNU_BUILD_ID.to_le_bytes(),
    );
    put(&mut bytes, note_offset + 12, b"GNU\0");
    put(&mut bytes, note_offset + 16, build_id);
    bytes
}

#[test]
fn recorded_build_ids_come_only_from_saved_bytes_of_the_first_mapping() {
    const BUILD_ID: &[u8] = &[0xab; 20];
    let recorded = |saved: Vec<u8>, mapping_end: u64| {
        let mut notes = minimal_notes();
        notes.push(note(
            elf::NT_FILE,
            file_note(PAGE_SIZE, &[(0x10000, mapping_end, 0, "/lib/a.so")]),
        ));
        let load = Load {
            address: 0x10000,
            memory: 0x2000,
            saved,
        };

        let core = parse_bytes(core_bytes(&notes, &[load])).unwrap();
        recorded_build_id(&core, &image_mappings(&core.files)[0]).unwrap()
    };

    assert_eq!(
        recorded(image_header(0x200, BUILD_ID), 0x12000).as_deref(),
        Some(BUILD_ID)
    );

    let late = image_header(0x1800, BUILD_ID);
    assert_eq!(recorded(late.clone(), 0x12000).as_deref(), Some(BUILD_ID));
    assert_eq!(recorded(late.clone(), 0x11000), None);
    assert_eq!(recorded(late[..0x1000].to_vec(), 0x12000), None);
    assert_eq!(recorded(Vec::new(), 0x12000), None);
    assert_eq!(recorded(page(0x7f), 0x12000), None);
}

#[test]
fn mappings_must_follow_the_segments_or_the_loaders_gaps_between_them() {
    const BASE: u64 = 0x7f00_0000_0000;
    let segments = [
        FileSegment {
            address: 0,
            file_offset: 0,
            file_size: 0x1e_6a7c,
            memory_size: 0x1e_6a7c,
            writable: false,
            executable: true,
        },
        FileSegment {
            address: 0x3e_7618,
            file_offset: 0x1e_7618,
            file_size: 0x5248,
            memory_size: 0x94c8,
            writable: true,
            executable: false,
        },
    ];
    let mismatch = |extra: &[(u64, u64, u64)]| {
        let mut mappings = vec![
            (0, 0x1e_7000, 0),
            (0x3e_7000, 0x3e_b000, 0x1e_7000),
            (0x3e_b000, 0x3e_d000, 0x1e_b000),
        ];
        mappings.extend_from_slice(extra);
        let image = ImageMappings {
            path: PathBuf::from("/lib/libc.so.6"),
            mappings: mappings
                .into_iter()
                .map(|(start, end, file_offset)| CoreFileMapping {
                    start: BASE + start,
                    end: BASE + end,
                    file_offset,
                    path: PathBuf::from("/lib/libc.so.6"),
                })
                .collect(),
        };

        placement_mismatch(&image, &segments, LoadBias::new(BASE))
            .map(|detail| detail.contains(&format!("{:#x}", BASE + extra[0].0)))
    };

    assert_eq!(mismatch(&[(0x1e_7000, 0x3e_7000, 0x1e_7000)]), None);
    assert_eq!(mismatch(&[(0x2e_7000, 0x2e_8000, 0x2e_7000)]), None);

    for wrong in [
        (0x1e_7000, 0x3e_7000, 0x1e_8000),
        (0x1e_7000, 0x3e_8000, 0x1e_7000),
        (0x3f_0000, 0x3f_1000, 0x3f_0000),
        (0x3f_1000, 0x3f_2000, 0x3f_1000),
    ] {
        assert_eq!(mismatch(&[wrong]), Some(true), "{wrong:x?}");
    }
}

use proptest::prelude::*;

use crate::inspect::memory::MemoryAccessError;

const SPAN: u64 = 48;

#[derive(Debug, Clone)]
struct ModelSegment {
    start: u64,
    end: u64,
    recorded: u64,
    saved: u64,
}

#[derive(Debug, Clone)]
struct Model {
    segments: Vec<ModelSegment>,

    core: Vec<u8>,
    backings: Vec<FileBacking>,
}

impl std::fmt::Debug for FileBacking {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FileBacking")
            .field("start", &self.start)
            .field("end", &self.end)
            .field("file_offset", &self.file_offset)
            .field("data", &self.data.len())
            .finish()
    }
}

const HEADER: u64 = 3;

impl Model {
    fn file_offsets(&self) -> impl Iterator<Item = u64> + '_ {
        self.segments.iter().scan(HEADER, |offset, segment| {
            let this = *offset;
            *offset += segment.saved;
            Some(this)
        })
    }

    fn byte(&self, address: u64) -> Option<u8> {
        for (segment, file_offset) in self.segments.iter().zip(self.file_offsets()) {
            if !(segment.start..segment.end).contains(&address) {
                continue;
            }

            let offset = address - segment.start;
            if offset < segment.saved {
                return Some(self.core[usize::try_from(file_offset + offset).unwrap()]);
            }
            if offset < segment.recorded {
                return None;
            }
        }

        let backing = self
            .backings
            .iter()
            .find(|backing| (backing.start..backing.end).contains(&address))?;
        let offset = backing.file_offset.checked_add(address - backing.start)?;
        backing.data.get(usize::try_from(offset).ok()?).copied()
    }

    fn bytes(&self, address: u64, size: usize) -> Option<Vec<u8>> {
        (0..size as u64)
            .map(|offset| self.byte(address.checked_add(offset)?))
            .collect()
    }

    fn memory(&self) -> CoreMemory {
        let segments = self
            .segments
            .iter()
            .zip(self.file_offsets())
            .map(|(segment, file_offset)| CoreSegment {
                start: segment.start,
                end: segment.end,
                file_offset,
                recorded: segment.recorded,
                saved: segment.saved,
                flags: elf::PF_R,
            })
            .collect();
        let core = CoreDump::new(
            CoreBytes::Memory(self.core.clone().into()),
            ParsedCore {
                target: crate::TargetDescription::X86_64,
                address_bits: None,
                process: CoreProcess {
                    pid: 1,
                    name: "".into(),
                    arguments: "".into(),
                },
                threads: Vec::new(),
                auxv: Vec::new(),
                files: Vec::new(),
                macho_images: Vec::new(),
                segments,
            },
        );
        CoreMemory::new(Arc::new(core), self.backings.clone())
    }
}

fn ranges(base: u64, fewest: usize, most: usize) -> impl Strategy<Value = Vec<Range<u64>>> {
    prop::collection::btree_set(0..=SPAN, 2 * fewest..=2 * most).prop_map(move |points| {
        let points = points.into_iter().collect::<Vec<_>>();
        points
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[start, end]| base + start..base + end)
            .collect()
    })
}

fn pattern(seed: u8, length: usize) -> Vec<u8> {
    (0..length)
        .map(|index| seed.wrapping_add(u8::try_from(index % 256).unwrap().wrapping_mul(37)))
        .collect()
}

fn model() -> impl Strategy<Value = Model> {
    crate::test_strategies::u64_edges()
        .prop_map(|edge| edge.min(u64::MAX - SPAN))
        .prop_flat_map(|base| {
            let segments = ranges(base, 1, 3).prop_flat_map(|ranges| {
                ranges
                    .into_iter()
                    .map(|range| {
                        let length = range.end - range.start;
                        (0..=length, any::<prop::sample::Index>()).prop_map(
                            move |(recorded, saved)| ModelSegment {
                                start: range.start,
                                end: range.end,
                                recorded,
                                saved: u64::try_from(
                                    saved.index(usize::try_from(recorded).unwrap() + 1),
                                )
                                .unwrap(),
                            },
                        )
                    })
                    .collect::<Vec<_>>()
            });
            let backings = ranges(base, 0, 2).prop_flat_map(|ranges| {
                ranges
                    .into_iter()
                    .map(|range| {
                        (
                            prop_oneof![4 => 0..8_u64, 1 => Just(u64::MAX - 4)],
                            0..=usize::try_from(SPAN).unwrap() + 8,
                            any::<u8>(),
                        )
                            .prop_map(
                                move |(file_offset, length, seed)| FileBacking {
                                    start: range.start,
                                    end: range.end,
                                    file_offset,
                                    data: pattern(seed, length).into(),
                                },
                            )
                    })
                    .collect::<Vec<_>>()
            });
            (Just(base), segments, backings, any::<u8>())
        })
        .prop_map(|(_, segments, backings, seed)| {
            let saved = segments.iter().map(|segment| segment.saved).sum::<u64>();
            Model {
                core: pattern(seed, usize::try_from(HEADER + saved).unwrap()),
                segments,
                backings,
            }
        })
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(512))]

    /// A read succeeds exactly when the model holds every byte it
    /// asks for, with those bytes, however it splits across saved
    /// bytes, truncation, and file backings. A word reads as far as
    /// its leading bytes are readable.
    #[test]
    fn core_reads_follow_the_byte_model(
        (model, reads) in model().prop_flat_map(|model| {
            let base = model.segments[0].start;
            let reads = prop::collection::vec((0..SPAN + 8, 0..=16_usize), 1..8);
            (Just(model), reads.prop_map(move |reads| {
                reads
                    .into_iter()
                    .map(|(offset, size)| (base.saturating_add(offset), size))
                    .collect::<Vec<_>>()
            }))
        })
    ) {
        let memory = model.memory();
        for (address, size) in reads {
            let mut buffer = vec![0; size];
            let read = memory.read(address, &mut buffer).map(|()| buffer);
            match (model.bytes(address, size), read) {
                (Some(expected), Ok(read)) => prop_assert_eq!(read, expected),
                (None, Err(CoreMemoryError::Unavailable)) => {}
                (expected, read) => prop_assert!(
                    false,
                    "a read of {size} at {address:#x}: expected {expected:?}, got {read:?}"
                ),
            }

            let readable = (0..8)
                .take_while(|offset| {
                    address.checked_add(*offset).and_then(|byte| model.byte(byte)).is_some()
                })
                .count();
            let mut word = model.bytes(address, readable).unwrap();
            word.resize(8, 0);
            let word = u64::from_le_bytes(word.try_into().unwrap());
            match (readable, crate::core_file::post_mortem::read_word(&memory, address)) {
                (8, Ok(read)) => prop_assert_eq!(read, word),
                (0, Err(MemoryAccessError::Inaccessible)) => {}
                (readable, Err(MemoryAccessError::Partial { word: read, readable: count })) => {
                    prop_assert_eq!((read, count), (word, readable));
                }
                (readable, read) => prop_assert!(
                    false,
                    "a word at {address:#x}, {readable} readable: got {:?}",
                    read.map_err(|error| matches!(error, MemoryAccessError::Inaccessible))
                ),
            }
        }
    }
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(512))]

    /// A verified image backs the bytes of its mappings that lie in its
    /// read-only segments, each from the file offset its mapping gives.
    #[test]
    fn an_image_backs_the_read_only_parts_of_its_mappings(
        (base, mappings, read_only, length, seed) in crate::test_strategies::u64_edges()
            .prop_map(|edge| edge.min(u64::MAX - SPAN))
            .prop_flat_map(|base| {
                let mappings = ranges(base, 1, 2).prop_flat_map(|ranges| {
                    ranges
                        .into_iter()
                        .map(|range| {
                            prop_oneof![4 => 0..16_u64, 1 => Just(u64::MAX - 4)]
                                .prop_map(move |file_offset| (range.clone(), file_offset))
                        })
                        .collect::<Vec<_>>()
                });
                (Just(base), mappings, ranges(base, 1, 2), 0..=2 * SPAN, any::<u8>())
            })
    ) {
        let data: Arc<[u8]> = pattern(seed, usize::try_from(length).unwrap()).into();
        let image = ImageMappings {
            path: "/lib/a.so".into(),
            mappings: mappings
                .iter()
                .map(|(range, file_offset)| CoreFileMapping {
                    start: range.start,
                    end: range.end,
                    file_offset: *file_offset,
                    path: "/lib/a.so".into(),
                })
                .collect(),
        };
        let model = Model {
            segments: Vec::new(),
            core: vec![0; usize::try_from(HEADER).unwrap()],
            backings: FileBacking::for_image(&image, &data, &read_only),
        };
        let memory = model.memory();

        for address in base..base + SPAN {
            let expected = mappings
                .iter()
                .find(|(range, _)| range.contains(&address))
                .filter(|_| read_only.iter().any(|range| range.contains(&address)))
                .and_then(|(range, file_offset)| {
                    let offset = file_offset.checked_add(address - range.start)?;
                    data.get(usize::try_from(offset).ok()?).copied()
                });
            let mut byte = [0];
            let read = memory.read(address, &mut byte).map(|()| byte[0]);
            match (expected, read) {
                (Some(expected), Ok(read)) => prop_assert_eq!(read, expected),
                (None, Err(CoreMemoryError::Unavailable)) => {}
                (expected, read) => prop_assert!(
                    false,
                    "the byte at {address:#x}: expected {expected:?}, got {read:?}"
                ),
            }
        }
    }
}

#[test]
fn aarch64_elf_core_decodes_prstatus_fpsimd_and_arm_tls() {
    let mut prstatus_arm = vec![0_u8; AARCH64_PRSTATUS_SIZE];
    put(
        &mut prstatus_arm,
        PRSTATUS_SIGNAL_OFFSET,
        &11_u16.to_le_bytes(),
    );
    put(
        &mut prstatus_arm,
        PRSTATUS_PID_OFFSET,
        &4242_i32.to_le_bytes(),
    );
    put(
        &mut prstatus_arm,
        PRSTATUS_REGISTERS_OFFSET,
        &0x1111_2222_3333_4444_u64.to_le_bytes(),
    );
    put(
        &mut prstatus_arm,
        PRSTATUS_REGISTERS_OFFSET + 29 * 8,
        &0xffff_0000_0000_1000_u64.to_le_bytes(),
    );
    put(
        &mut prstatus_arm,
        PRSTATUS_REGISTERS_OFFSET + 30 * 8,
        &0x0000_aaaa_bbbb_0010_u64.to_le_bytes(),
    );
    put(
        &mut prstatus_arm,
        PRSTATUS_REGISTERS_OFFSET + 31 * 8,
        &0xffff_0000_0000_0fe0_u64.to_le_bytes(),
    );
    put(
        &mut prstatus_arm,
        PRSTATUS_REGISTERS_OFFSET + 32 * 8,
        &0x0000_aaaa_bbbb_0040_u64.to_le_bytes(),
    );
    put(
        &mut prstatus_arm,
        PRSTATUS_REGISTERS_OFFSET + 33 * 8,
        &0x6000_0000_u64.to_le_bytes(),
    );

    let mut prfpreg_arm = vec![0_u8; AARCH64_PRFPREG_SIZE];
    put(
        &mut prfpreg_arm,
        0,
        &0xdead_beef_cafe_babe_u128.to_le_bytes(),
    );
    put(&mut prfpreg_arm, 512, &0x1000_0010_u32.to_le_bytes());
    put(&mut prfpreg_arm, 516, &0x0200_0000_u32.to_le_bytes());

    let notes = [
        note(
            elf::NT_PRPSINFO,
            prpsinfo(4242, b"arm64_app", b"arm64_app --flag"),
        ),
        note(elf::NT_PRSTATUS, prstatus_arm),
        note(elf::NT_PRFPREG, prfpreg_arm),
        Note {
            owner: b"LINUX",
            kind: NT_ARM_TLS,
            descriptor: 0x0000_ffff_9999_0000_u64.to_le_bytes().to_vec(),
        },
    ];
    let bytes = core_bytes_for_machine(elf::EM_AARCH64, &notes, &[]);
    let core = CoreDump::from_bytes(bytes.into()).expect("parse EM_AARCH64 ELF core");
    assert_eq!(core.target(), crate::TargetDescription::AARCH64_LINUX);
    assert_eq!(core.process.pid, 4242);
    assert_eq!(&*core.process.name, "arm64_app");

    let thread = core.thread(4242).expect("thread 4242");
    assert_eq!(thread.current_signal, 11);
    let arm_regs = thread.registers.as_aarch64().expect("aarch64 registers");
    assert_eq!(arm_regs.x[0], 0x1111_2222_3333_4444);
    assert_eq!(arm_regs.fp, 0xffff_0000_0000_1000);
    assert_eq!(arm_regs.lr, 0x0000_aaaa_bbbb_0010);
    assert_eq!(arm_regs.sp, 0xffff_0000_0000_0fe0);
    assert_eq!(arm_regs.pc, 0x0000_aaaa_bbbb_0040);
    assert_eq!(arm_regs.cpsr, 0x6000_0000);
    assert_eq!(arm_regs.tpidrro, 0x0000_ffff_9999_0000);

    let fp = thread
        .xstate
        .as_ref()
        .and_then(FloatingRegisters::as_aarch64)
        .expect("aarch64 fpsimd");
    assert_eq!(u128::from_le_bytes(fp.v[0]), 0xdead_beef_cafe_babe);
    assert_eq!(fp.fpsr, 0x1000_0010);
    assert_eq!(fp.fpcr, 0x0200_0000);
}
