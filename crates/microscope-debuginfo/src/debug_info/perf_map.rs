//! Parser and unwinder for Linux `perf-<pid>.map` JIT symbol tables.
//!
//! Turns perf-map entries (and optional copied machine code) into a `DebugInfo`
//! whose unwinder lazily proves `x86_64` stack frames from each function's code.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use super::x86_64::frames::{CodeFrame, CodeFrames, frame_caller, frame_cfa};
use super::{DebugInfo, UnwindInfo};
use crate::unwind::{MemoryReader, RegisterFile, UnwindStep};
use microscope_core::{
    AddressRange, CodeRole, ImageAddress, ModuleImageId, SymbolBinding, SymbolExtent,
    SymbolExtentProvenance, SymbolId, SymbolInfo, SymbolKind, UnwindTermination, VirtualAddress,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub start: u64,
    pub end: u64,
    pub name: Arc<str>,
}

/// Parses complete newline-terminated lines from a perf map and returns the
/// byte offset consumed so partial trailing writes by a running JIT can be retried.
pub fn parse(text: &[u8]) -> (Vec<Entry>, usize) {
    let lines = text
        .iter()
        .rposition(|byte| *byte == b'\n')
        .and_then(|last| text.get(..=last))
        .unwrap_or_default();
    let complete = lines.len();
    let entries = lines
        .split(|byte| *byte == b'\n')
        .filter_map(entry)
        .collect();

    (entries, complete)
}

fn entry(line: &[u8]) -> Option<Entry> {
    let mut fields = line.splitn(3, |byte| *byte == b' ');
    let hex = |field: &[u8]| {
        let text = std::str::from_utf8(field).ok()?;
        let digits = text
            .strip_prefix("0x")
            .or_else(|| text.strip_prefix("0X"))
            .unwrap_or(text);
        u64::from_str_radix(digits, 16).ok()
    };

    let start = hex(fields.next()?)?;
    let size = hex(fields.next()?)?;
    let name = String::from_utf8_lossy(fields.next()?);
    let end = start.checked_add(size).filter(|end| *end > start)?;

    Some(Entry {
        start,
        end,
        name: name.trim_end_matches('\r').into(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Jitted {
    pub entry: Entry,
    pub code: Option<Arc<[u8]>>,
}

#[cfg(test)]
pub fn load(
    path: &Path,
    id: ModuleImageId,
    range: AddressRange<ImageAddress>,
    jitted: &[Jitted],
) -> Result<DebugInfo, crate::model::SealError> {
    load_with_options(path, id, range, jitted, &[], false)
}

/// Loads JIT symbol entries into a `DebugInfo`.
///
/// Optionally attaches `jitdump` source-line mappings and enables RBP
/// frame-pointer fallback unwinding when machine code is unavailable or
/// `CodeFrames::analyze` cannot prove a frame.
pub fn load_with_options(
    path: &Path,
    id: ModuleImageId,
    range: AddressRange<ImageAddress>,
    jitted: &[Jitted],
    debug_lines: &[super::jitdump::DebugLine],
    frame_pointer_fallback: bool,
) -> Result<DebugInfo, crate::model::SealError> {
    load_with_options_for(
        path,
        id,
        range,
        jitted,
        debug_lines,
        frame_pointer_fallback,
        microscope_core::TargetDescription::X86_64,
    )
}

pub fn load_with_options_for(
    path: &Path,
    id: ModuleImageId,
    range: AddressRange<ImageAddress>,
    jitted: &[Jitted],
    debug_lines: &[super::jitdump::DebugLine],
    frame_pointer_fallback: bool,
    target: microscope_core::TargetDescription,
) -> Result<DebugInfo, crate::model::SealError> {
    let functions = within(range, jitted);
    let (files, lines) = build_lines(&functions, debug_lines);
    let tables = crate::model::seal(
        target,
        range,
        crate::model::ModuleMetadata {
            symbols: symbols(&functions),
            files,
            lines,
            ..crate::model::ModuleMetadata::default()
        },
    )?;

    let binding = crate::model::Binding {
        path: Arc::new(path.to_path_buf()),
        debug_path: None,
        id,
    };
    let image = Arc::new(crate::ModuleImage::bind(&binding, Arc::new(tables))?);

    let unwind = PerfMapUnwind {
        target,
        functions: functions
            .values()
            .map(|function| {
                (
                    function.entry.start,
                    Function {
                        end: function.entry.end,
                        code: function.code.clone(),
                        frames: OnceLock::new(),
                    },
                )
            })
            .collect(),
        frame_pointer_fallback,
    };

    Ok(DebugInfo {
        unwind: Arc::new(unwind),
        variables: super::dwarf::no_variables(&image),
        image,
    })
}

fn build_lines(
    functions: &BTreeMap<u64, &Jitted>,
    debug_lines: &[super::jitdump::DebugLine],
) -> (crate::image::lines::Files, crate::image::lines::LineTables) {
    let mut files = crate::image::lines::Files::default();
    let mut tables = crate::image::lines::LineTables::default();
    if debug_lines.is_empty() || functions.is_empty() {
        return (files, tables);
    }

    let mut per_func: BTreeMap<u64, Vec<&super::jitdump::DebugLine>> = BTreeMap::new();
    for line in debug_lines {
        if let Some((&start, _)) = functions
            .range(..=line.address)
            .next_back()
            .filter(|(_, func)| line.address < func.entry.end)
        {
            per_func.entry(start).or_default().push(line);
        }
    }

    for (start, mut entries) in per_func {
        let Some(func) = functions.get(&start) else {
            continue;
        };
        entries.sort_by_key(|entry| entry.address);
        entries.dedup_by_key(|entry| entry.address);
        if tables.begin_sequence().is_err() {
            break;
        }
        for (idx, entry) in entries.iter().enumerate() {
            let next_end = entries
                .get(idx + 1)
                .map_or(func.entry.end, |next| next.address)
                .min(func.entry.end);
            if next_end <= entry.address {
                continue;
            }
            let file_id = files.intern(std::path::PathBuf::from(entry.file.as_ref()));
            let Ok(row) = tables.push_row(&crate::image::lines::Row {
                address: entry.address,
                file: Some(file_id),
                line: u64::from(entry.line),
                column: 0,
                statement: true,
                ..crate::image::lines::Row::default()
            }) else {
                break;
            };
            let _ = tables.push_range(
                AddressRange {
                    start: ImageAddress::new(entry.address),
                    end: ImageAddress::new(next_end),
                },
                row,
                true,
            );
        }
    }

    (files, tables)
}

pub fn load_runtime_code(
    path: &Path,
    id: ModuleImageId,
    range: AddressRange<ImageAddress>,
    jitted: &[Jitted],
) -> Result<DebugInfo, crate::model::SealError> {
    load_runtime_code_for(
        path,
        id,
        range,
        jitted,
        microscope_core::TargetDescription::X86_64,
    )
}

pub fn load_runtime_code_for(
    path: &Path,
    id: ModuleImageId,
    range: AddressRange<ImageAddress>,
    jitted: &[Jitted],
    target: microscope_core::TargetDescription,
) -> Result<DebugInfo, crate::model::SealError> {
    let symbols = symbols(&within(range, jitted))
        .into_iter()
        .map(|symbol| SymbolInfo {
            role: CodeRole::Interpreter,
            ..symbol
        })
        .collect();
    super::runtime_code::load_named_for(path, id, range, symbols, target)
}

fn within(range: AddressRange<ImageAddress>, jitted: &[Jitted]) -> BTreeMap<u64, &Jitted> {
    let mut functions: BTreeMap<u64, &Jitted> = BTreeMap::new();
    for function in jitted {
        let Entry { start, end, .. } = function.entry;
        if start < range.start.get() || end > range.end.get() {
            continue;
        }

        // Later map entries win when a JIT recycles code memory for a new function.
        let overlapped: Vec<u64> = functions
            .range(..end)
            .rev()
            .take_while(|(_, earlier)| earlier.entry.end > start)
            .map(|(start, _)| *start)
            .collect();
        for start in overlapped {
            functions.remove(&start);
        }

        functions.insert(start, function);
    }

    functions
}

/// The role of code a perf map names: V8's JavaScript, which `--perf-basic-prof` marks `JS:`,
/// runs in the runtime.
#[must_use]
pub fn role(name: &str) -> CodeRole {
    if name.starts_with("JS:")
        || name.starts_with("JSC-Thunk:")
        || name.starts_with("JSC-ExtraCTIThunk:")
        || name.starts_with("JSC-DFG-OSRExit")
        || name.starts_with("JSC-FTL-OSRExit")
    {
        CodeRole::Interpreter
    } else {
        CodeRole::Ordinary
    }
}

fn symbols(functions: &BTreeMap<u64, &Jitted>) -> Vec<SymbolInfo> {
    functions
        .values()
        .enumerate()
        .map(|(index, function)| {
            let range = AddressRange {
                start: ImageAddress::new(function.entry.start),
                end: ImageAddress::new(function.entry.end),
            };
            SymbolInfo {
                id: SymbolId::new(u32::try_from(index).unwrap_or(u32::MAX)),
                name: Arc::clone(&function.entry.name),
                address: range.start,
                kind: SymbolKind::Function,
                binding: SymbolBinding::Local,
                exported: false,
                extent: Some(SymbolExtent {
                    range,
                    provenance: SymbolExtentProvenance::Declared,
                }),
                storage: None,
                role: role(&function.entry.name),
            }
        })
        .collect()
}

struct PerfMapUnwind {
    target: microscope_core::TargetDescription,
    functions: BTreeMap<u64, Function>,
    frame_pointer_fallback: bool,
}

struct Function {
    end: u64,
    code: Option<Arc<[u8]>>,

    frames: OnceLock<CodeFrames>,
}

impl PerfMapUnwind {
    fn frame(&self, address: ImageAddress) -> Result<CodeFrame, UnwindTermination> {
        let address = address.get();
        let unknown = UnwindTermination::NoUnwindInfo {
            address: VirtualAddress::new(address),
        };
        if self.target.architecture != microscope_core::Architecture::X86_64 {
            return Err(unknown);
        }
        let Some((start, function)) = self
            .functions
            .range(..=address)
            .next_back()
            .filter(|(_, function)| address < function.end)
        else {
            return Err(unknown);
        };

        let Some(code) = &function.code else {
            return Err(unknown);
        };

        function
            .frames
            .get_or_init(|| CodeFrames::analyze(code))
            .at(address - start)
            .ok_or(unknown)
    }
}

impl UnwindInfo for PerfMapUnwind {
    fn cfa(
        &self,
        address: ImageAddress,
        registers: &RegisterFile,
        memory: &mut dyn MemoryReader,
    ) -> Result<VirtualAddress, UnwindTermination> {
        match self.frame(address) {
            Ok(frame) => frame_cfa(frame, registers),
            Err(_) if self.frame_pointer_fallback => super::runtime_code::cfa_at_for(
                self.target,
                VirtualAddress::new(address.get()),
                registers,
                memory,
            ),
            Err(err) => Err(err),
        }
    }

    fn unwind(
        &self,
        address: ImageAddress,
        registers: &RegisterFile,
        memory: &mut dyn MemoryReader,
    ) -> Result<UnwindStep, UnwindTermination> {
        match self.frame(address) {
            Ok(frame) => frame_caller(frame, registers, memory),
            Err(_) if self.frame_pointer_fallback => super::runtime_code::caller_at_for(
                self.target,
                VirtualAddress::new(address.get()),
                registers,
                memory,
            ),
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unwind::{FramePointerRule, PROGRAM_COUNTER, STACK_POINTER};

    fn named(start: u64, end: u64, name: &str) -> Entry {
        Entry {
            start,
            end,
            name: name.into(),
        }
    }

    #[test]
    fn a_map_names_functions_by_its_complete_lines() {
        let text = b"7f0000001000 10 py::leaf:/srv/app.py\n\
                     0x7f0000001010 0x8 py::<module>:/srv/a b.py\r\n\
                     not a line\n\
                     7f0000002000 0 empty\n\
                     ffffffffffffffff 2 past the end\n\
                     7f0000003000 10 cut sh";
        let (entries, read) = parse(text);
        assert_eq!(
            entries,
            [
                named(0x7f00_0000_1000, 0x7f00_0000_1010, "py::leaf:/srv/app.py"),
                named(
                    0x7f00_0000_1010,
                    0x7f00_0000_1018,
                    "py::<module>:/srv/a b.py"
                ),
            ]
        );
        assert_eq!(&text[read..], b"7f0000003000 10 cut sh");
        assert_eq!(parse(b"cut"), (Vec::new(), 0));
    }

    struct Words(BTreeMap<u64, u64>);

    impl MemoryReader for Words {
        fn read_u64(&mut self, address: VirtualAddress) -> Option<u64> {
            self.0.get(&address.get()).copied()
        }
    }

    const NO_FRAME_POINTER: &[u8] = &[
        0x48, 0x83, 0xec, 0x08, 0xff, 0xd1, 0x48, 0x83, 0xc4, 0x08, 0xc3,
    ];
    const FRAME_POINTER: &[u8] = &[0x55, 0x48, 0x89, 0xe5, 0xff, 0xd1, 0x5d, 0xc3];

    fn loaded(functions: &[(u64, &str, Option<&[u8]>)]) -> DebugInfo {
        let jitted: Vec<Jitted> = functions
            .iter()
            .map(|&(start, name, code)| Jitted {
                entry: named(start, start + 16, name),
                code: code.map(Arc::from),
            })
            .collect();

        load(
            Path::new("/tmp/perf-1.map"),
            ModuleImageId::new(0),
            AddressRange {
                start: ImageAddress::new(0x1000),
                end: ImageAddress::new(0x2000),
            },
            &jitted,
        )
        .expect("the map loads")
    }

    #[test]
    fn functions_are_named_and_unwound_by_what_their_code_proves() {
        let info = loaded(&[
            (0x1000, "py::without", Some(NO_FRAME_POINTER)),
            (0x1010, "py::with", Some(FRAME_POINTER)),
            (0x1020, "unread", None),
        ]);
        let name = |address| {
            info.image
                .symbolize(ImageAddress::new(address))
                .map(|symbol| symbol.name)
        };
        assert_eq!(name(0x1005).as_deref(), Some("py::without"));
        assert_eq!(name(0x101f).as_deref(), Some("py::with"));
        assert_eq!(name(0x1030), None);

        let mut memory = Words(BTreeMap::from([
            (0x5010, 0xaaaa),
            (0x6000, 0x7000),
            (0x6008, 0xbbbb),
        ]));
        let registers = RegisterFile::new([
            (STACK_POINTER, 0x5008),
            (crate::unwind::FRAME_POINTER, 0x9000),
        ]);
        let step = info
            .unwind
            .unwind(ImageAddress::new(0x1005), &registers, &mut memory)
            .expect("unwinds");
        assert_eq!(step.cfa.get(), 0x5018);
        assert_eq!(
            step.registers,
            RegisterFile::new([
                (PROGRAM_COUNTER, 0xaaaa),
                (STACK_POINTER, 0x5018),
                (crate::unwind::FRAME_POINTER, 0x9000)
            ])
        );

        let registers = RegisterFile::new([
            (STACK_POINTER, 0x5ff0),
            (crate::unwind::FRAME_POINTER, 0x6000),
        ]);
        let step = info
            .unwind
            .unwind(ImageAddress::new(0x1015), &registers, &mut memory)
            .expect("unwinds");
        assert_eq!(
            step.registers,
            RegisterFile::new([
                (PROGRAM_COUNTER, 0xbbbb),
                (STACK_POINTER, 0x6010),
                (crate::unwind::FRAME_POINTER, 0x7000)
            ])
        );

        assert_eq!(
            info.unwind.frame_pointer_rule(ImageAddress::new(0x1015)),
            FramePointerRule::Kept
        );
        assert_eq!(
            info.unwind.frame_pointer_rule(ImageAddress::new(0x1005)),
            FramePointerRule::NotKept
        );

        for unknown in [0x1025, 0x1030, 0x100b] {
            assert!(
                matches!(
                    info.unwind
                        .unwind(ImageAddress::new(unknown), &registers, &mut memory),
                    Err(UnwindTermination::NoUnwindInfo { .. })
                ),
                "{unknown:#x}"
            );
        }
    }

    #[test]
    fn a_later_function_replaces_those_it_overlaps() {
        let jitted = [
            Jitted {
                entry: named(0x1000, 0x1010, "first"),
                code: None,
            },
            Jitted {
                entry: named(0x1010, 0x1020, "second"),
                code: None,
            },
            Jitted {
                entry: named(0x1008, 0x1018, "reused"),
                code: None,
            },
            Jitted {
                entry: named(0x1ff8, 0x2008, "outside"),
                code: None,
            },
        ];

        let info = load(
            Path::new("/tmp/perf-1.map"),
            ModuleImageId::new(0),
            AddressRange {
                start: ImageAddress::new(0x1000),
                end: ImageAddress::new(0x2000),
            },
            &jitted,
        )
        .expect("the map loads");

        let names: Vec<_> = info
            .image
            .symbols()
            .map(|symbol| symbol.name().to_owned())
            .collect();
        assert_eq!(names, ["reused"]);
    }

    #[test]
    fn frame_pointer_fallback_unwinds_unread_jit_code_and_attaches_debug_lines() {
        let jitted = [Jitted {
            entry: named(0x1000, 0x1040, "JSC-FTL: hotJs#By760H"),
            code: None,
        }];
        let debug_lines = [super::super::jitdump::DebugLine {
            address: 0x1010,
            line: 42,
            file: "/app/bench.js".into(),
        }];
        let info = load_with_options(
            Path::new("/tmp/jit-1.dump"),
            ModuleImageId::new(0),
            AddressRange {
                start: ImageAddress::new(0x1000),
                end: ImageAddress::new(0x2000),
            },
            &jitted,
            &debug_lines,
            true,
        )
        .expect("loads with fallback and debug lines");

        let mut memory = Words(BTreeMap::from([(0x6000, 0x7000), (0x6008, 0xcccc)]));
        let registers = RegisterFile::new([
            (STACK_POINTER, 0x5ff0),
            (crate::unwind::FRAME_POINTER, 0x6000),
        ]);
        let step = info
            .unwind
            .unwind(ImageAddress::new(0x1018), &registers, &mut memory)
            .expect("falls back to RBP unwinding");
        assert_eq!(
            step.registers,
            RegisterFile::new([
                (PROGRAM_COUNTER, 0xcccc),
                (STACK_POINTER, 0x6010),
                (crate::unwind::FRAME_POINTER, 0x7000),
            ])
        );
        let line = info
            .image
            .line_entry_containing(ImageAddress::new(0x1018))
            .expect("has jitdump debug line");
        assert_eq!(line.location.line.get(), 42);
    }

    #[test]
    fn aarch64_jit_code_load_skips_x86_decoder_and_uses_aarch64_fp_fallback() {
        // Construct arm64 machine code bytes whose byte pattern would confuse x86_64
        // prologue decoding if `PerfMapUnwind::frame` did not check `self.target.architecture`.
        let arm64_code: Arc<[u8]> = Arc::from([
            0xfd, 0x7b, 0xbf, 0xa9, // stp x29, x30, [sp, #-16]!
            0xfd, 0x03, 0x00, 0x91, // mov x29, sp
            0x20, 0x00, 0x80, 0x52, // mov w0, #1
            0xfd, 0x7b, 0xc1, 0xa8, // ldp x29, x30, [sp], #16
            0xc0, 0x03, 0x5f, 0xd6, // ret
        ]);
        let jitted = [Jitted {
            entry: named(0x2000, 0x2040, "V8:jitHot"),
            code: Some(arm64_code),
        }];
        let info = load_with_options_for(
            Path::new("/tmp/jit-arm64.dump"),
            ModuleImageId::new(1),
            AddressRange {
                start: ImageAddress::new(0x2000),
                end: ImageAddress::new(0x3000),
            },
            &jitted,
            &[],
            true,
            microscope_core::TargetDescription::AARCH64_MACOS,
        )
        .expect("loads aarch64 jitdump");

        let mut memory = Words(BTreeMap::from([(0x8000, 0x9000), (0x8008, 0x1_0000_4400)]));
        let registers = RegisterFile::new([
            (crate::unwind::aarch64::SP, 0x7ff0),
            (crate::unwind::aarch64::FP, 0x8000),
            (crate::unwind::aarch64::LR, 0x1_0000_2010),
        ]);
        let step = info
            .unwind
            .unwind(ImageAddress::new(0x2008), &registers, &mut memory)
            .expect("falls back to arm64 x29/x30 unwinding");
        assert_eq!(
            step.registers.get(crate::unwind::aarch64::PC),
            Some(0x1_0000_4400)
        );
        assert_eq!(step.registers.get(crate::unwind::aarch64::FP), Some(0x9000));
        assert_eq!(step.cfa.get(), 0x8010);
    }
}
