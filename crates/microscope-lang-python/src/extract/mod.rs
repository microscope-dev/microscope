//! Discovers CPython runtime metadata and struct layouts from ELF, Mach-O, and
//! PE/COFF binaries.
//!
//! CPython 3.13+ embeds a `_Py_DebugOffsets` table in `.PyRuntime` prefixed with
//! `"xdebugpy"`. Because that table omits internal fields needed for inspection,
//! we cross-check it against pre-generated `(OS, Architecture)` header layouts
//! and merge the two; CPython 3.12 relies solely on exact-version generated layouts.

mod schemas;

#[rustfmt::skip]
#[path = "layouts.gen.rs"]
mod layouts;

#[cfg(test)]
mod conformance;

use std::sync::Arc;

use object::{BinaryFormat, Object, ObjectSection, ObjectSymbol};

use crate::layout::{
    Constant, FREE_THREADED, Field, GENERATED_TABLE, MAX_STRUCTURE, PyVersion, PythonLayout,
    PythonRuntime, TARGET_TABLE,
};
use microscope_core::{
    AddressRange, Architecture, CodeRole, FunctionInfo, ImageAddress, SymbolInfo,
};

pub(super) const RUNTIME_SECTION: &str = ".PyRuntime";
pub(super) const MACHO_RUNTIME_SECTION: &str = "PyRuntime";

const COOKIE: &[u8; 8] = b"xdebugpy";

const TABLE_START: usize = 24;

const _: () = assert!(
    TABLE_START == COOKIE.len() + 2 * 8,
    "the table's offsets begin past the cookie, the version word, and the flag word"
);

#[expect(
    clippy::indexing_slicing,
    reason = "const-evaluated byte comparison bounded by i < a.len() == b.len()"
)]
const fn bytes_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

#[expect(
    clippy::indexing_slicing,
    reason = "a const block fails the build on an index out of bounds"
)]
const _: () = {
    let mut at = 0;
    while at < layouts::GENERATED.len() {
        let generated = &layouts::GENERATED[at];
        let version = PyVersion(generated.version);
        assert!(version.major() == 3, "a generated layout is of CPython 3");
        assert!(
            12 <= version.minor() && version.minor() <= 15,
            "a generated layout is of a minor version microscope reads"
        );
        assert!(
            !generated.free_threaded || version.minor() >= 13,
            "a generated free-threaded layout is of 3.13 or later"
        );

        if let Some(base_name) = generated.base {
            let mut found = false;
            let mut prev = 0;
            while prev < at {
                if bytes_eq(
                    layouts::GENERATED[prev].name.as_bytes(),
                    base_name.as_bytes(),
                ) {
                    found = true;
                    break;
                }
                prev += 1;
            }
            assert!(
                found,
                "a generated layout's base must name an earlier entry in GENERATED"
            );
        }

        let fields = generated.fields;
        let mut field = 0;
        while field < fields.len() {
            assert!(
                fields[field].1 != u32::MAX,
                "a generated offset is not the one a layout keeps for an absent field"
            );
            let mut before = 0;
            while before < field {
                assert!(
                    fields[before].0 as usize != fields[field].0 as usize,
                    "a generated layout places each field once"
                );
                before += 1;
            }
            field += 1;
        }

        let removed = generated.removed_fields;
        let mut rem = 0;
        while rem < removed.len() {
            let mut before = 0;
            while before < rem {
                assert!(
                    removed[before] as usize != removed[rem] as usize,
                    "a generated layout removes each field once"
                );
                before += 1;
            }
            rem += 1;
        }

        let constants = generated.constants;
        let mut constant = 0;
        while constant < constants.len() {
            let mut before = 0;
            while before < constant {
                assert!(
                    constants[before].0 as usize != constants[constant].0 as usize,
                    "a generated layout gives each constant once"
                );
                before += 1;
            }
            constant += 1;
        }

        at += 1;
    }
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PythonOs {
    Linux,
    Macos,
    Windows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PythonPlatform {
    os: PythonOs,
    arch: Architecture,
}

impl PythonPlatform {
    #[cfg(test)]
    const LINUX_X86_64: Self = Self {
        os: PythonOs::Linux,
        arch: Architecture::X86_64,
    };

    #[cfg(test)]
    const MACOS_ARM64: Self = Self {
        os: PythonOs::Macos,
        arch: Architecture::Aarch64,
    };

    fn from_object<'data, R: object::ReadRef<'data>>(
        object: &object::File<'data, R>,
    ) -> Result<Self, Arc<str>> {
        let os = match object.format() {
            BinaryFormat::Elf => PythonOs::Linux,
            BinaryFormat::MachO => PythonOs::Macos,
            BinaryFormat::Pe => PythonOs::Windows,
            other => {
                return Err(
                    format!("microscope has no CPython layout for {other:?} binaries").into(),
                );
            }
        };
        let arch = match object.architecture() {
            object::Architecture::X86_64 => Architecture::X86_64,
            object::Architecture::Aarch64 => Architecture::Aarch64,
            other => {
                return Err(
                    format!("microscope has no CPython layout for {other:?} binaries").into(),
                );
            }
        };
        Ok(Self { os, arch })
    }

    const fn label(self) -> &'static str {
        match (self.os, self.arch) {
            (PythonOs::Linux, Architecture::X86_64) => "linux-x86_64",
            (PythonOs::Linux, Architecture::Aarch64) => "linux-arm64",
            (PythonOs::Macos, Architecture::Aarch64) => "macos-arm64",
            (PythonOs::Macos, Architecture::X86_64) => "macos-x86_64",
            (PythonOs::Windows, Architecture::X86_64) => "windows-x86_64",
            (PythonOs::Windows, Architecture::Aarch64) => "windows-arm64",
        }
    }
}

const fn starts_with_bytes(mut haystack: &[u8], mut prefix: &[u8]) -> bool {
    while let [p, p_rest @ ..] = prefix {
        let [h, h_rest @ ..] = haystack else {
            return false;
        };
        if *h != *p {
            return false;
        }
        haystack = h_rest;
        prefix = p_rest;
    }
    true
}

const fn generated_platform(name: &str) -> PythonPlatform {
    let bytes = name.as_bytes();
    if starts_with_bytes(bytes, b"macos-arm64-") {
        PythonPlatform {
            os: PythonOs::Macos,
            arch: Architecture::Aarch64,
        }
    } else if starts_with_bytes(bytes, b"macos-x86_64-") {
        PythonPlatform {
            os: PythonOs::Macos,
            arch: Architecture::X86_64,
        }
    } else if starts_with_bytes(bytes, b"linux-arm64-") {
        PythonPlatform {
            os: PythonOs::Linux,
            arch: Architecture::Aarch64,
        }
    } else if starts_with_bytes(bytes, b"windows-x86_64-") {
        PythonPlatform {
            os: PythonOs::Windows,
            arch: Architecture::X86_64,
        }
    } else if starts_with_bytes(bytes, b"windows-arm64-") {
        PythonPlatform {
            os: PythonOs::Windows,
            arch: Architecture::Aarch64,
        }
    } else {
        assert!(
            !starts_with_bytes(bytes, b"macos-")
                && !starts_with_bytes(bytes, b"linux-")
                && !starts_with_bytes(bytes, b"windows-"),
            "any OS-prefixed CPython generated layout must include an explicit architecture"
        );
        PythonPlatform {
            os: PythonOs::Linux,
            arch: Architecture::X86_64,
        }
    }
}

#[expect(
    clippy::indexing_slicing,
    reason = "a const block fails the build on an index out of bounds"
)]
const _: () = {
    let mut at = 0;
    while at < layouts::GENERATED.len() {
        let _ = generated_platform(layouts::GENERATED[at].name);
        at += 1;
    }
};

pub(super) struct Generated {
    pub name: &'static str,
    pub base: Option<&'static str>,

    pub version: u32,
    pub free_threaded: bool,
    pub fields: &'static [(Field, u32)],
    pub removed_fields: &'static [Field],
    pub constants: &'static [(Constant, u8)],
}

impl Generated {
    fn layout(&self) -> PythonLayout {
        let mut layout = self
            .base
            .and_then(|base_name| {
                layouts::GENERATED
                    .iter()
                    .find(|entry| entry.name == base_name)
            })
            .map_or_else(PythonLayout::default, Self::layout);
        for &field in self.removed_fields {
            layout.clear_field(field);
        }
        for &(field, offset) in self.fields {
            layout.set_field(field, u64::from(offset));
        }

        for &(constant, value) in self.constants {
            layout.set_constant(constant, value);
        }

        layout
    }
}

pub fn generated(name: &str) -> Option<PythonLayout> {
    layouts::GENERATED
        .iter()
        .find(|generated| generated.name == name)
        .map(Generated::layout)
}

const REQUIRED: [Field; 34] = [
    Field::RuntimeInterpretersHead,
    Field::InterpreterNext,
    Field::InterpreterThreadsHead,
    Field::ThreadSize,
    Field::ThreadNext,
    Field::ThreadCurrentFrame,
    Field::ThreadNativeId,
    Field::FrameSize,
    Field::FramePrevious,
    Field::FrameExecutable,
    Field::FrameInstruction,
    Field::FrameLocalsplus,
    Field::FrameOwner,
    Field::CodeSize,
    Field::CodeFilename,
    Field::CodeQualname,
    Field::CodeLinetable,
    Field::CodeFirstlineno,
    Field::CodeCodeAdaptive,
    Field::CodeLocalsplusnames,
    Field::CodeLocalspluskinds,
    Field::CodeArgcount,
    Field::CodeKwonlyargcount,
    Field::CodeFlags,
    Field::ObjectType,
    Field::VarObjectSize,
    Field::TupleItems,
    Field::TupleSize,
    Field::BytesSize,
    Field::BytesData,
    Field::UnicodeState,
    Field::UnicodeLength,
    Field::UnicodeAsciiSize,
    Field::UnicodeCompactSize,
];

pub fn carries_runtime<'data, R: object::ReadRef<'data>>(object: &object::File<'data, R>) -> bool {
    runtime_section(object).is_some()
}

fn runtime_section<'data, 'file, R: object::ReadRef<'data>>(
    object: &'file object::File<'data, R>,
) -> Option<object::Section<'data, 'file, R>> {
    object
        .section_by_name(RUNTIME_SECTION)
        .or_else(|| object.section_by_name(MACHO_RUNTIME_SECTION))
        .filter(|section| section.size() > 0)
}

pub fn early_runtime<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> Option<(PythonRuntime, Option<ImageAddress>)> {
    let runtime = runtime(object)?;
    let code_type = object
        .dynamic_symbols()
        .chain(object.symbols())
        .find(|symbol| {
            symbol.is_definition() && matches!(symbol.name(), Ok("PyCode_Type" | "_PyCode_Type"))
        })
        .map(|symbol| ImageAddress::new(symbol.address()));
    Some((runtime, code_type))
}

pub fn runtime<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> Option<PythonRuntime> {
    let section = runtime_section(object)?;
    let runtime = AddressRange {
        start: ImageAddress::new(section.address()),
        end: ImageAddress::new(section.address().saturating_add(section.size())),
    };
    let bytes = section.data().ok().filter(|bytes| !bytes.is_empty());
    let (version, flags, layout) = match PythonPlatform::from_object(object) {
        Ok(platform) => describe(bytes, py_version(object), platform),
        Err(reason) => (
            py_version(object).map_or(PyVersion(0), PyVersion),
            0,
            Err(reason),
        ),
    };
    debug_assert_eq!(
        flags & !(FREE_THREADED | TARGET_TABLE | GENERATED_TABLE),
        0,
        "the runtime of CPython {version} sets only defined flags, not {flags:#x}"
    );
    debug_assert!(
        runtime.start <= runtime.end,
        "the .PyRuntime section ends at image address {:#x}, before its start {:#x}",
        runtime.end,
        runtime.start
    );
    debug_assert!(
        layout.is_err() || flags & GENERATED_TABLE != 0,
        "a layout of CPython {version} is at least partly generated, but its flags are {flags:#x}"
    );
    debug_assert!(
        layout.is_err() || version.minor() < 13 || flags & TARGET_TABLE != 0,
        "a layout of CPython {version} comes from its offsets table, but its flags are {flags:#x}"
    );
    Some(PythonRuntime {
        version,
        flags,
        runtime,
        layout: layout.and_then(|layout| validated(version, flags & FREE_THREADED != 0, layout)),
    })
}

fn describe(
    bytes: Option<&[u8]>,
    symbol: Option<u32>,
    platform: PythonPlatform,
) -> (PyVersion, u16, Result<PythonLayout, Arc<str>>) {
    let Some(table) = bytes.filter(|bytes| bytes.starts_with(COOKIE)) else {
        let Some(version) = symbol.map(PyVersion) else {
            return (
                PyVersion(0),
                0,
                Err(
                    "it has no offsets table and names no Py_Version, so its version is unknown"
                        .into(),
                ),
            );
        };

        let layout = if version.minor() >= 13 {
            Err(format!("CPython {version} has no offsets table in its .PyRuntime section").into())
        } else if version.major() == 3 && version.minor() == 12 && version.is_final() {
            generated_minor(version, false, platform)
        } else {
            generated_exactly(version, false, platform)
        };
        return (version, GENERATED_TABLE, layout);
    };

    let word = |at: usize| {
        table
            .get(at..at + 8)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u64::from_le_bytes)
    };
    let (Some(version), Some(free_threaded)) = (word(8), word(16)) else {
        return (
            PyVersion(0),
            TARGET_TABLE,
            Err("its offsets table is cut short".into()),
        );
    };

    let Ok(version) = u32::try_from(version).map(PyVersion) else {
        return (
            PyVersion(0),
            TARGET_TABLE,
            Err(format!("its offsets table names version {version:#x}, which is none").into()),
        );
    };

    let free_threaded = match free_threaded {
        0 => false,
        1 => true,
        _ => {
            return (
                version,
                TARGET_TABLE,
                Err(
                    format!("its offsets table's free_threaded is {free_threaded}, not 0 or 1")
                        .into(),
                ),
            );
        }
    };
    let flags = TARGET_TABLE | GENERATED_TABLE | if free_threaded { FREE_THREADED } else { 0 };
    if let Some(symbol) = symbol.filter(|symbol| *symbol != version.0) {
        let named = PyVersion(symbol);
        return (
            version,
            flags,
            Err(format!("its Py_Version, {named}, is not its offsets table's, {version}").into()),
        );
    }

    (
        version,
        flags,
        from_table(version, free_threaded, table, platform),
    )
}

fn matches_platform(name: &str, platform: PythonPlatform) -> bool {
    generated_platform(name) == platform
}

fn structure(field: Field) -> &'static str {
    match field {
        Field::DebugEnabled => "interpreter_state",
        Field::DebugEvalBreaker | Field::DebugSupport => "thread_state",
        Field::DebugPending | Field::DebugScript | Field::DebugScriptSize => "debugger_support",
        _ => match field.name().split_once('.') {
            Some(("thread_state_impl", _)) => "thread_state",
            Some((name, _)) => name,
            None => "",
        },
    }
}

/// Trusts generated layouts one structure at a time. For each structure,
/// unpublished fields are kept only when every generated build for this
/// `(minor, free_threaded, platform)` that agrees with `_Py_DebugOffsets` on
/// that structure's published fields also agrees on the unpublished field.
/// Every offset published by `_Py_DebugOffsets` is always used verbatim.
fn by_structure(
    candidates: &[(&str, PythonLayout)],
    named: &[(Field, u64)],
) -> Option<PythonLayout> {
    let mut layout = candidates.first()?.1.clone();
    for &field in Field::ALL {
        layout.clear_field(field);
    }

    for &field in Field::ALL {
        let group = structure(field);
        let mut agreeing = candidates.iter().filter(|(_, candidate)| {
            named
                .iter()
                .filter(|&&(other, _)| structure(other) == group)
                .all(|&(other, offset)| candidate.field(other).is_none_or(|own| own == offset))
        });
        let Some((_, first)) = agreeing.next() else {
            continue;
        };
        let Some(offset) = first.field(field) else {
            continue;
        };
        if agreeing.all(|(_, other)| other.field(field) == Some(offset)) {
            layout.set_field(field, offset);
        }
    }

    for &(field, offset) in named {
        layout.set_field(field, offset);
    }

    Some(layout)
}

/// Merges CPython's embedded `_Py_DebugOffsets` table with checked generated
/// layouts for the same `(minor, free_threaded, platform)`. Prefers an exact
/// whole-layout match; when patch releases shift fields in one or more structs
/// (such as 3.14.0–3.14.4 vs 3.14.5+), falls back to per-structure merging so
/// published offsets are trusted and unpublished fields of shifted structs are
/// dropped rather than guessed.
fn from_table(
    version: PyVersion,
    free_threaded: bool,
    table: &[u8],
    platform: PythonPlatform,
) -> Result<PythonLayout, Arc<str>> {
    let build = if free_threaded { "free-threaded " } else { "" };
    let schema = match (version.major(), version.minor()) {
        (3, 13) => schemas::V3_13,
        (3, 14) => schemas::V3_14,
        (3, 15) => schemas::V3_15,
        _ => return Err(unsupported(version)),
    };

    let end = TABLE_START + 8 * schema.len();
    let offsets = table
        .get(TABLE_START..end)
        .ok_or_else(|| -> Arc<str> { "its offsets table is cut short".into() })?;
    debug_assert!(
        offsets.as_chunks::<8>().0.len() == schema.len(),
        "CPython 3.{}'s table has a word for each of its schema's {} names",
        version.minor(),
        schema.len()
    );
    let mut named = Vec::new();
    for (name, bytes) in schema.iter().zip(offsets.as_chunks::<8>().0) {
        let Some(field) = Field::named(name) else {
            continue;
        };

        // Standard builds still reserve slots for these free-threaded fields (typically 0).
        if !free_threaded
            && matches!(
                field,
                Field::FrameTlbcIndex | Field::CodeTlbc | Field::GilEnabled
            )
        {
            continue;
        }

        let offset = u64::from_le_bytes(*bytes);
        if offset >= u64::from(u32::MAX) {
            return Err(format!("its table puts {name} at {offset}, past any structure").into());
        }

        debug_assert!(
            named.iter().all(|&(other, _)| other != field),
            "CPython 3.{}'s schema names {} once",
            version.minor(),
            field.name()
        );
        named.push((field, offset));
    }

    let candidates = if version.is_final() {
        let candidates = layouts::GENERATED
            .iter()
            .filter(|generated| {
                PyVersion(generated.version).minor() == version.minor()
                    && generated.free_threaded == free_threaded
                    && matches_platform(generated.name, platform)
            })
            .map(|generated| (generated.name, generated.layout()))
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return Err(format!(
                "microscope has no layout of {build}CPython 3.{} on {}",
                version.minor(),
                platform.label()
            )
            .into());
        }
        candidates
    } else {
        vec![("", generated_exactly(version, free_threaded, platform)?)]
    };

    let mut agreeing = candidates.iter().filter(|(_, layout)| {
        named
            .iter()
            .all(|&(field, offset)| layout.field(field).is_none_or(|own| own == offset))
    });
    let layout = match agreeing.next() {
        Some((_, first)) if agreeing.all(|(_, other)| other == first) => {
            let mut layout = first.clone();
            for &(field, offset) in &named {
                layout.set_field(field, offset);
            }
            layout
        }
        _ => by_structure(&candidates, &named).ok_or_else(|| -> Arc<str> {
            format!(
                "microscope has no layout of {build}CPython 3.{} on {}",
                version.minor(),
                platform.label()
            )
            .into()
        })?,
    };

    Ok(layout)
}

/// Matches a final CPython 3.12 release (which predates `_Py_DebugOffsets`)
/// against the checked 3.12 generated layout, preferring an exact patch match.
fn generated_minor(
    version: PyVersion,
    free_threaded: bool,
    platform: PythonPlatform,
) -> Result<PythonLayout, Arc<str>> {
    if let Ok(exact) = generated_exactly(version, free_threaded, platform) {
        return Ok(exact);
    }

    let mut matching = layouts::GENERATED.iter().filter(|generated| {
        PyVersion(generated.version).minor() == version.minor()
            && generated.free_threaded == free_threaded
            && matches_platform(generated.name, platform)
    });
    let Some(first) = matching.next() else {
        return generated_exactly(version, free_threaded, platform);
    };
    let layout = first.layout();
    if matching.any(|other| other.layout() != layout) {
        return generated_exactly(version, free_threaded, platform);
    }
    Ok(layout)
}

fn generated_exactly(
    version: PyVersion,
    free_threaded: bool,
    platform: PythonPlatform,
) -> Result<PythonLayout, Arc<str>> {
    layouts::GENERATED
        .iter()
        .find(|generated| {
            generated.version == version.0
                && generated.free_threaded == free_threaded
                && matches_platform(generated.name, platform)
        })
        .map(Generated::layout)
        .ok_or_else(|| {
            if version.major() == 3 && (12..=15).contains(&version.minor()) {
                let known = layouts::GENERATED
                    .iter()
                    .filter(|generated| {
                        PyVersion(generated.version).minor() == version.minor()
                            && generated.free_threaded == free_threaded
                            && matches_platform(generated.name, platform)
                    })
                    .map(|generated| {
                        format!("{} ({})", PyVersion(generated.version), generated.name)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                if known.is_empty() {
                    let build = if free_threaded { "free-threaded " } else { "" };
                    format!(
                        "microscope has no layout of {build}CPython 3.{} on {}",
                        version.minor(),
                        platform.label()
                    )
                    .into()
                } else {
                    format!(
                        "CPython {version} is not a release microscope has checked the layout of; \
                         it has checked {known}"
                    )
                    .into()
                }
            } else {
                unsupported(version)
            }
        })
}

fn unsupported(version: PyVersion) -> Arc<str> {
    format!("CPython {version} is not supported: microscope reads 3.12 through 3.15").into()
}

const THREAD_LOCAL_BYTECODE: [Field; 4] = [
    Field::FrameTlbcIndex,
    Field::CodeTlbc,
    Field::CodeArraySize,
    Field::CodeArrayEntries,
];

const READ_WHOLE: [Field; 6] = [
    Field::ThreadSize,
    Field::FrameSize,
    Field::CodeSize,
    Field::UnicodeCompactSize,
    Field::DictEntrySize,
    Field::DictUnicodeEntrySize,
];

#[expect(
    clippy::too_many_lines,
    reason = "checks every extracted CPython field offset and size invariant in one validation table"
)]
fn validated(
    version: PyVersion,
    free_threaded: bool,
    layout: PythonLayout,
) -> Result<PythonLayout, Arc<str>> {
    debug_assert_eq!(
        version.major(),
        3,
        "only a layout of CPython 3 is validated, not CPython {version}'s"
    );
    debug_assert!(
        (12..=15).contains(&version.minor()),
        "only a layout of a minor version microscope reads is validated, not CPython {version}'s"
    );
    debug_assert!(
        !free_threaded || version.minor() >= 13,
        "only a layout of 3.13 or later is free-threaded, not CPython {version}'s"
    );
    let thread_local = if free_threaded && version.minor() >= 14 {
        &THREAD_LOCAL_BYTECODE[..]
    } else {
        &[]
    };

    if let Some(missing) = REQUIRED
        .iter()
        .chain(thread_local)
        .find(|field| !layout.has(**field))
    {
        return Err(format!("CPython {version}'s layout has no {}", missing.name()).into());
    }

    if let Some((field, size)) = READ_WHOLE
        .iter()
        .filter_map(|&field| Some((field, layout.field(field)?)))
        .find(|(_, size)| *size > MAX_STRUCTURE)
    {
        return Err(format!(
            "CPython {version}'s layout makes {} {size} bytes",
            field.name()
        )
        .into());
    }

    for &field in Field::ALL {
        let Some(offset) = layout.field(field) else {
            continue;
        };

        let Some(size) = structure_size(field).and_then(|size| layout.field(size)) else {
            continue;
        };

        if offset >= size {
            return Err(format!(
                "CPython {version}'s layout puts {} at {offset}, past its structure's {size} bytes",
                field.name()
            )
            .into());
        }
    }

    let owners = [
        Constant::OwnerThread,
        Constant::OwnerGenerator,
        Constant::OwnerFrameObject,
        Constant::OwnerEntry,
    ]
    .map(|owner| layout.constant(owner));
    if owners
        .iter()
        .enumerate()
        .any(|(at, owner)| owners.iter().take(at).any(|before| before == owner))
    {
        return Err(format!("CPython {version}'s frame owners {owners:?} repeat").into());
    }

    // Validate monotonic ordering of `_gil_runtime_state` and any post-`_gil`
    // `PyInterpreterState` fields (whose offsets depend on target pthread
    // mutex/condvar sizes).
    if let Some(gil) = layout.field(Field::InterpreterGil) {
        let mut gil_last = gil;
        for inner in [Field::InterpreterGilHolder, Field::InterpreterGilLocked] {
            if let Some(off) = layout.field(inner) {
                if off < gil {
                    return Err(format!(
                        "CPython {version}'s layout places {} ({off}) before _gil ({gil})",
                        inner.name()
                    )
                    .into());
                }
                gil_last = gil_last.max(off);
            }
        }
        for post_gil in [
            Field::DebugEnabled,
            Field::InterpreterAsyncioTasksHead,
            Field::InterpreterStaticTypes,
            Field::InterpreterStaticExtensionTypes,
        ] {
            if let Some(off) = layout.field(post_gil)
                && off <= gil_last
            {
                return Err(format!(
                    "CPython {version}'s layout places post-_gil {} ({off}) inside or before _gil ({gil_last})",
                    post_gil.name()
                )
                .into());
            }
        }
    }

    for (start_field, end_field) in [
        (
            Field::InterpreterStaticTypes,
            Field::InterpreterStaticTypesEnd,
        ),
        (
            Field::InterpreterStaticExtensionTypes,
            Field::InterpreterStaticExtensionTypesEnd,
        ),
    ] {
        if let (Some(start), Some(end)) = (layout.field(start_field), layout.field(end_field))
            && end < start
        {
            return Err(format!(
                "CPython {version}'s layout places {} ({end}) before {} ({start})",
                end_field.name(),
                start_field.name()
            )
            .into());
        }
    }

    Ok(layout)
}

const fn structure_size(field: Field) -> Option<Field> {
    use Field::{
        CodeArgcount, CodeFilename, CodeFirstlineno, CodeFlags, CodeKwonlyargcount, CodeLinetable,
        CodeLocalspluskinds, CodeLocalsplusnames, CodeName, CodeNlocalsplus, CodeQualname,
        CodeSize, CodeTlbc, FrameBuiltins, FrameExecutable, FrameFunction, FrameGlobals,
        FrameInstruction, FrameLocals, FrameOwner, FramePrevious, FrameSize, FrameTlbcIndex,
        ThreadBaseFrame, ThreadCurrentFrame, ThreadGilRequested, ThreadHoldsGil, ThreadId,
        ThreadInterp, ThreadNativeId, ThreadNext, ThreadPrev, ThreadSize,
    };

    match field {
        ThreadPrev | ThreadNext | ThreadInterp | ThreadCurrentFrame | ThreadBaseFrame
        | ThreadId | ThreadNativeId | ThreadHoldsGil | ThreadGilRequested => Some(ThreadSize),
        FramePrevious | FrameExecutable | FrameInstruction | FrameOwner | FrameTlbcIndex
        | FrameGlobals | FrameBuiltins | FrameLocals | FrameFunction => Some(FrameSize),

        CodeFilename | CodeName | CodeQualname | CodeLinetable | CodeFirstlineno | CodeArgcount
        | CodeKwonlyargcount | CodeLocalsplusnames | CodeLocalspluskinds | CodeTlbc | CodeFlags
        | CodeNlocalsplus => Some(CodeSize),

        _ => None,
    }
}

#[expect(
    clippy::indexing_slicing,
    reason = "a const block fails the build on an index out of bounds"
)]
const _: () = {
    let mut at = 0;
    while at < Field::ALL.len() {
        if let Some(size) = structure_size(Field::ALL[at]) {
            assert!(
                structure_size(size).is_none(),
                "a structure's size is in no structure"
            );

            let mut found = false;
            let mut whole = 0;
            while whole < READ_WHOLE.len() {
                found |= READ_WHOLE[whole] as usize == size as usize;
                whole += 1;
            }
            assert!(
                found,
                "a structure whose fields are checked against its size is read whole, so its size is bounded"
            );
        }
        at += 1;
    }
};

fn py_version<'data, R: object::ReadRef<'data>>(object: &object::File<'data, R>) -> Option<u32> {
    let symbol = object
        .dynamic_symbols()
        .chain(object.symbols())
        .find(|symbol| {
            matches!(symbol.name(), Ok("Py_Version" | "_Py_Version")) && symbol.is_definition()
        })?;
    let address = symbol.address();
    let section = object.section_by_index(symbol.section_index()?).ok()?;
    let bytes = section.data_range(address, 4).ok()??;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

pub fn is_asyncio<'data, R: object::ReadRef<'data>>(object: &object::File<'data, R>) -> bool {
    if !microscope_debuginfo::debug_info::elf::strtab_might_contain(object, b"PyInit__asyncio") {
        return false;
    }
    object
        .symbols()
        .chain(object.dynamic_symbols())
        .any(|symbol| {
            matches!(symbol.name(), Ok("PyInit__asyncio" | "_PyInit__asyncio"))
                && symbol.is_definition()
        })
}

pub fn assign_roles(
    functions: &mut [FunctionInfo],
    symbols: &mut [SymbolInfo],
    role: fn(&str) -> Option<CodeRole>,
) {
    for function in functions {
        if function.role == CodeRole::Ordinary
            && let Some(role) = role(&function.name)
        {
            function.role = role;
        }
    }

    for symbol in symbols {
        if symbol.role == CodeRole::Ordinary
            && let Some(role) = role(&symbol.name)
        {
            symbol.role = role;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(
        version: u32,
        free_threaded: bool,
        schema: &[&str],
        fields: usize,
        layout: &PythonLayout,
    ) -> Vec<u8> {
        let mut bytes = COOKIE.to_vec();
        bytes.extend(u64::from(version).to_le_bytes());
        bytes.extend(u64::from(free_threaded).to_le_bytes());
        for (position, name) in schema.iter().enumerate().take(fields) {
            let offset = Field::named(name)
                .and_then(|field| layout.field(field))
                .unwrap_or(position as u64 + 8);
            bytes.extend(offset.to_le_bytes());
        }

        bytes
    }

    fn table_of(name: &str, schema: &[&str]) -> (u32, Vec<u8>) {
        let generated = layouts::GENERATED
            .iter()
            .find(|generated| generated.name == name)
            .unwrap_or_else(|| panic!("{name} is in the matrix"));
        let bytes = table(
            generated.version,
            generated.free_threaded,
            schema,
            schema.len(),
            &generated.layout(),
        );

        (generated.version, bytes)
    }

    #[test]
    fn a_table_is_completed_by_the_build_it_agrees_with() {
        let static_types = |name| {
            let (version, bytes) = table_of(name, schemas::V3_14);
            let layout = describe(Some(&bytes), Some(version), PythonPlatform::LINUX_X86_64)
                .2
                .expect("a layout");
            layout.field(Field::InterpreterStaticTypes)
        };
        let older = generated("3.14").expect("3.14 is in the matrix");
        let newer = generated("standalone-3.14").expect("standalone-3.14 is in the matrix");
        assert_eq!(
            static_types("3.14"),
            older.field(Field::InterpreterStaticTypes)
        );
        assert_eq!(
            static_types("standalone-3.14"),
            newer.field(Field::InterpreterStaticTypes)
        );

        let thread_size = |name| {
            let (version, bytes) = table_of(name, schemas::V3_13);
            let layout = describe(Some(&bytes), Some(version), PythonPlatform::LINUX_X86_64)
                .2
                .expect("a layout");
            layout.field(Field::ThreadSize)
        };
        let py313 = generated("3.13").expect("3.13 is in the matrix");
        let debian313 = generated("debian-3.13").expect("debian-3.13 is in the matrix");
        assert_ne!(
            py313.field(Field::ThreadSize),
            debian313.field(Field::ThreadSize)
        );
        assert_eq!(thread_size("3.13"), py313.field(Field::ThreadSize));
        assert_eq!(
            thread_size("debian-3.13"),
            debian313.field(Field::ThreadSize)
        );

        let (version, mut bytes) = table_of("3.14", schemas::V3_14);
        let at = TABLE_START
            + 8 * schemas::V3_14
                .iter()
                .position(|name| *name == "interpreter_state.gil_runtime_state")
                .expect("3.14's table places the GIL");
        bytes[at..at + 8].copy_from_slice(&1u64.to_le_bytes());

        // When one structure's published offset differs from checked builds (as in 3.14.0–3.14.4),
        // trust the published table, drop unpublished fields of that structure, and keep
        // unpublished fields of structures whose published offsets still agree.
        let shifted = describe(Some(&bytes), Some(version), PythonPlatform::LINUX_X86_64)
            .2
            .expect("per-structure fallback reads shifted patch releases");
        let shifted = validated(PyVersion(version), false, shifted).expect("shifted layout valid");
        assert_eq!(shifted.field(Field::InterpreterGil), Some(1));
        assert_eq!(
            shifted.field(Field::InterpreterCevalGil),
            older.field(Field::InterpreterCevalGil)
        );
        assert_eq!(shifted.field(Field::InterpreterStaticTypes), None);
        assert_eq!(shifted.field(Field::InterpreterStaticExtensionTypes), None);
        assert_eq!(shifted.field(Field::DictUsed), older.field(Field::DictUsed));
        assert_eq!(
            shifted.field(Field::FrameSize),
            older.field(Field::FrameSize)
        );
        assert_eq!(shifted.field(Field::CodeSize), older.field(Field::CodeSize));

        // Free-threaded 3.13 has no generated layout and must still be refused rather than guessed.
        let (py313_ver, mut ft313) = table_of("3.13", schemas::V3_13);
        ft313[16..24].copy_from_slice(&1u64.to_le_bytes());
        let refused = describe(Some(&ft313), Some(py313_ver), PythonPlatform::LINUX_X86_64)
            .2
            .expect_err("free-threaded 3.13 has no layout");
        assert!(refused.contains("free-threaded CPython 3.13"), "{refused}");
    }

    #[test]
    fn a_table_that_names_no_offset_or_flag_is_refused() {
        let (version, mut bytes) = table_of("3.14", schemas::V3_14);
        let at = TABLE_START
            + 8 * schemas::V3_14
                .iter()
                .position(|name| *name == "code_object.qualname")
                .expect("3.14's table places co_qualname");
        bytes[at..at + 8].copy_from_slice(&u64::from(u32::MAX).to_le_bytes());

        let refused = describe(Some(&bytes), Some(version), PythonPlatform::LINUX_X86_64)
            .2
            .expect_err("no structure is that long");
        assert!(refused.contains("past any structure"), "{refused}");

        let (version, mut bytes) = table_of("3.14", schemas::V3_14);
        bytes[16..24].copy_from_slice(&2u64.to_le_bytes());
        let refused = describe(Some(&bytes), Some(version), PythonPlatform::LINUX_X86_64)
            .2
            .expect_err("2 is no flag");
        assert!(refused.contains("free_threaded"), "{refused}");
    }

    #[test]
    fn versions_microscope_has_not_checked_are_refused_by_name() {
        let refused = |bytes: Option<&[u8]>, symbol| match describe(
            bytes,
            symbol,
            PythonPlatform::LINUX_X86_64,
        )
        .2
        {
            Err(reason) => reason.to_string(),
            Ok(_) => panic!("{symbol:x?} was read"),
        };

        assert!(refused(None, Some(0x030c_00b3)).contains("CPython 3.12.0b3 is not a release"));
        assert!(refused(None, Some(0x030b_04f0)).contains("3.11.4 is not supported"));
        assert!(refused(None, Some(0x020c_0df0)).contains("2.12.13 is not supported"));
        assert!(refused(None, Some(0x030d_02f0)).contains("has no offsets table"));
        assert!(refused(None, None).contains("version is unknown"));
        let none = PythonLayout::default();
        let next = table(
            0x0310_00f0,
            false,
            schemas::V3_15,
            schemas::V3_15.len(),
            &none,
        );
        assert!(refused(Some(&next), Some(0x0310_00f0)).contains("3.16.0 is not supported"));
        let (_, mut four) = table_of("3.14", schemas::V3_14);
        four[8..16].copy_from_slice(&0x040e_04f0u64.to_le_bytes());
        assert!(refused(Some(&four), Some(0x040e_04f0)).contains("4.14.4 is not supported"));
        let beta = table(
            0x030f_00b3,
            false,
            schemas::V3_15,
            schemas::V3_15.len(),
            &none,
        );
        assert!(refused(Some(&beta), Some(0x030f_00b3)).contains("3.15.0b3 is not a release"));
        let cut = table(0x030d_0df0, false, schemas::V3_13, 3, &none);
        assert!(refused(Some(&cut), None).contains("cut short"));
        let other = table(
            0x030d_0df0,
            false,
            schemas::V3_13,
            schemas::V3_13.len(),
            &none,
        );
        assert!(refused(Some(&other), Some(0x030d_0cf0)).contains("is not its offsets table's"));
    }

    #[test]
    fn a_checked_312_release_is_read_by_its_generated_layout() {
        let checked = layouts::GENERATED
            .iter()
            .find(|generated| generated.name == "3.12")
            .expect("3.12 is in the matrix");
        for (raw, expected) in [
            (0x030c_0df0, "3.12.13".to_string()),
            (0x030c_0ef0, "3.12.14".to_string()),
            (checked.version, PyVersion(checked.version).to_string()),
        ] {
            let (version, flags, layout) =
                describe(Some(&[1, 0, 0, 0]), Some(raw), PythonPlatform::LINUX_X86_64);
            assert_eq!(version.to_string(), expected);
            assert_eq!(flags, GENERATED_TABLE);
            let layout = validated(version, false, layout.expect("a layout")).expect("valid");
            assert!(layout.has(Field::CframeCurrentFrame));
        }
    }

    #[test]
    fn platform_matching_isolates_os_and_architecture_combinations() {
        let (mac_ver, mac_bytes) = table_of("macos-arm64-3.14", schemas::V3_14);
        let mac_layout = describe(Some(&mac_bytes), Some(mac_ver), PythonPlatform::MACOS_ARM64)
            .2
            .expect("macos-arm64-3.14 layout");
        let mac_validated = validated(PyVersion(mac_ver), false, mac_layout).expect("valid");
        assert_eq!(mac_validated.field(Field::DebugEnabled), Some(8124));

        // Linux arm64, macOS x86_64, and Windows x86_64 must never silently misbind
        // to Linux x86_64 or macOS arm64 layouts (even on 3.13 where V3_13 omits post-_gil offsets).
        let (py313_ver, py313_bytes) = table_of("3.13", schemas::V3_13);
        for (platform, expected_label) in [
            (
                PythonPlatform {
                    os: PythonOs::Linux,
                    arch: Architecture::Aarch64,
                },
                "linux-arm64",
            ),
            (
                PythonPlatform {
                    os: PythonOs::Macos,
                    arch: Architecture::X86_64,
                },
                "macos-x86_64",
            ),
            (
                PythonPlatform {
                    os: PythonOs::Windows,
                    arch: Architecture::X86_64,
                },
                "windows-x86_64",
            ),
        ] {
            let refused = describe(Some(&py313_bytes), Some(py313_ver), platform)
                .2
                .expect_err("unchecked OS/arch pair must not misbind");
            assert!(
                refused.contains(expected_label),
                "expected refusal naming {expected_label}, got: {refused}"
            );
        }

        // Post-_gil validation rejects a corrupted post-_gil field placed inside or before _gil.
        let mut bad_post_gil = mac_validated;
        bad_post_gil.set_field(Field::InterpreterAsyncioTasksHead, 7792);
        let err = validated(PyVersion(mac_ver), false, bad_post_gil).expect_err("post-_gil check");
        assert!(err.contains("post-_gil"), "{err}");

        // Every supported macOS arm64 CPython table (3.12–3.15 + free-threaded 3.14t/3.15t)
        // resolves and validates cleanly for PythonPlatform::MACOS_ARM64.
        for (name, schema, free_threaded) in [
            ("macos-arm64-3.12", None, false),
            ("macos-arm64-3.13", Some(schemas::V3_13), false),
            ("macos-arm64-3.14", Some(schemas::V3_14), false),
            ("macos-arm64-3.14t", Some(schemas::V3_14), true),
            ("macos-arm64-3.15", Some(schemas::V3_15), false),
            ("macos-arm64-3.15t", Some(schemas::V3_15), true),
        ] {
            let entry = layouts::GENERATED
                .iter()
                .find(|g| g.name == name)
                .unwrap_or_else(|| panic!("missing generated layout {name}"));
            assert_eq!(entry.free_threaded, free_threaded, "{name} free_threaded");
            let bytes = schema.map(|s| table_of(name, s).1);
            let table_slice = bytes.as_deref().or(Some(&[1, 0, 0, 0]));
            let (ver, flags, layout) = describe(
                table_slice,
                Some(entry.version),
                PythonPlatform::MACOS_ARM64,
            );
            assert_eq!(ver.0, entry.version, "{name} version");
            assert_eq!(
                flags & FREE_THREADED != 0,
                free_threaded,
                "{name} free_threaded flag"
            );
            let layout = layout.unwrap_or_else(|e| panic!("{name}: {e}"));
            validated(ver, free_threaded, layout)
                .unwrap_or_else(|e| panic!("{name} validation failed: {e}"));
        }
    }

    #[test]
    fn each_interpreter_in_the_matrix_agrees_with_its_headers() {
        let root = std::env::var_os("MICROSCOPE_CPYTHON")
            .expect("MICROSCOPE_CPYTHON names the interpreters; run tests in the dev shell");
        let mut checked = 0_usize;
        for generated in layouts::GENERATED
            .iter()
            .filter(|generated| std::path::Path::new(&root).join(generated.name).exists())
        {
            checked += 1;
            let module =
                conformance::runtime_module(&std::path::Path::new(&root).join(generated.name));
            let bytes = std::fs::read(module).expect("read the module");
            let object = object::File::parse(&*bytes).expect("parse the module");
            let runtime = runtime(&object).expect("a Python runtime");
            assert_eq!(
                (runtime.version.0, runtime.flags & FREE_THREADED != 0),
                (generated.version, generated.free_threaded),
                "{}",
                generated.name
            );

            let layout = runtime
                .layout
                .unwrap_or_else(|problem| panic!("{}: {problem}", generated.name));
            let headers = generated.layout();

            for &field in Field::ALL {
                assert_eq!(
                    layout.field(field),
                    headers.field(field),
                    "{}: {}",
                    generated.name,
                    field.name()
                );
            }

            assert_eq!(
                runtime.flags & TARGET_TABLE != 0,
                runtime.version.minor() >= 13,
                "{}",
                generated.name
            );
        }
        assert!(
            checked > 0,
            "MICROSCOPE_CPYTHON contained no matrix entries"
        );
    }

    #[test]
    fn a_layout_whose_structure_is_too_large_to_read_is_refused() {
        let generated = &layouts::GENERATED[0];
        for size in READ_WHOLE {
            let mut layout = generated.layout();
            layout.set_field(size, MAX_STRUCTURE + 1);

            let refused = validated(
                PyVersion(generated.version),
                generated.free_threaded,
                layout,
            )
            .expect_err(size.name());
            assert!(
                refused.contains(&format!("makes {} ", size.name())),
                "{refused}"
            );
        }
    }
}
