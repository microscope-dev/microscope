//! Main ELF and DWARF debug-information loader and CFI unwinder.
//!
//! Coordinates separate/supplementary/split DWARF loading, parallel unit indexing
//! (functions, line tables, types, variables, call sites), on-disk image caching,
//! and `.eh_frame`/`.debug_frame` stack unwinding.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use foldhash::{HashMap, HashMapExt};
use gimli::{
    BaseAddresses, CfaRule, ColumnType, DebugFrame, DwarfSections, EhFrame, Encoding, EndianSlice,
    EvaluationResult, Location, RegisterRule, RunTimeEndian, UnwindContext, UnwindExpression,
    UnwindSection, Value,
};

use object::{Object, ObjectSection, ObjectSegment, ObjectSymbol};
use rayon::prelude::*;

use super::separate::Supplementary;
use super::{DebugInfo, UnwindInfo};
use crate::ModuleImage;
use crate::image::lines::{Files, LineTables, Row, StatementsByAddress};
use crate::model::{Binding, ModuleMetadata};
use crate::unwind::{DwarfRegister, FramePointerRule, MemoryReader, RegisterFile, UnwindStep};
use microscope_core::{
    AddressRange, Architecture, BreakpointEntry, ByteOrder, CodeInstanceId, CodeInstanceInfo,
    CodeInstanceKind, ColumnNumber, EmbeddedSymbolTable, EntryProvenance, Error, FunctionId,
    FunctionInfo, ImageAddress, LineNumber, PointerWidth, Result, SourceLanguage, SourceLocation,
    TargetDescription, UnwindTermination, VirtualAddress,
};

#[derive(Debug, thiserror::Error)]
pub(in crate::debug_info) enum DwarfError {
    #[error("failed to read debug information: {0}")]
    Io(#[from] std::io::Error),

    #[error("malformed object file: {0}")]
    Object(#[from] object::Error),

    #[error(transparent)]
    Section(#[from] super::compressed::SectionError),

    #[error("not an ELF or Mach-O file")]
    NotElf,

    #[error("{0}")]
    MachoSlice(#[from] super::macho::MachoSliceError),

    #[error(
        "the file is truncated: its ELF headers describe {described} bytes, but it has {length}"
    )]
    Truncated { described: u64, length: u64 },

    #[error(
        "it is a relocatable object file, whose DWARF has relocations only a linker applies; \
         debug the executable or shared library it is linked into"
    )]
    Relocatable,

    #[error("it is a core dump, not a program; open it as a core dump")]
    CoreDump,

    #[error("malformed DWARF: {0}")]
    Dwarf(#[from] gimli::Error),

    #[error("its code is for {}, which this debugger does not support", architecture_name(*.0))]
    UnsupportedArchitecture(object::Architecture),

    #[error("{}", in_context(.error, .context))]
    Context { error: Box<Self>, context: String },

    #[error("DWARF references a supplementary file that was not read")]
    UnsupportedSupplementaryReference,

    #[error("DWARF reference {0:#x} is outside every unit of the supplementary file")]
    SupplementaryReferenceOutsideUnits(usize),

    #[error("{0}")]
    Supplementary(String),

    #[error(transparent)]
    LineTables(#[from] crate::image::lines::TooManyRows),

    #[error("DWARF entry depth cannot be represented")]
    InvalidEntryDepth,

    #[error("DWARF code range is reversed")]
    InvalidRange,

    #[error("DWARF debug-info reference {0:#x} is outside every loaded unit")]
    ReferenceOutsideUnits(usize),

    #[error("unsupported DWARF reference form")]
    UnsupportedReferenceForm,

    #[error("DWARF type signature {0:#018x} has no loaded definition")]
    TypeSignatureMissing(u64),

    #[error("DWARF type signature {0:#018x} has multiple definitions")]
    DuplicateTypeSignature(u64),

    #[error("DWARF reference targets an unsupported DIE at unit {unit}, offset {offset:#x}")]
    ReferencedFunctionMissing { unit: usize, offset: usize },

    #[error("DWARF reference cycle")]
    ReferenceCycle,

    #[error("internal error loading DWARF: {0}")]
    Internal(&'static str),

    #[error("malformed variable type metadata: {0}")]
    MalformedVariable(Arc<str>),

    #[error(
        "the debug information needs more than its load budget of {limit} bytes: {what} asked \
         for {requested} more"
    )]
    Budget {
        what: &'static str,
        limit: u64,
        requested: u64,
    },

    #[error(transparent)]
    Binding(crate::image::facts::Unbound),

    #[error("the debug information has more {0} than an image can hold")]
    TooMany(&'static str),

    #[error("the debug information does not fit an image: {0}")]
    Seal(Box<dyn std::error::Error + Send + Sync>),
}

impl DwarfError {
    fn within(self, context: impl FnOnce() -> String) -> Self {
        match self {
            Self::Context { .. } | Self::Budget { .. } => self,
            error => Self::Context {
                error: Box::new(error),
                context: context(),
            },
        }
    }
}

fn in_context(error: &DwarfError, context: &str) -> String {
    match error {
        DwarfError::Dwarf(error) => format!("malformed DWARF in {context}: {error}"),
        error => format!("{error}, in {context}"),
    }
}

fn architecture_name(architecture: object::Architecture) -> String {
    match architecture {
        object::Architecture::I386 => "32-bit x86".to_owned(),
        object::Architecture::X86_64_X32 => "the x32 ABI".to_owned(),
        object::Architecture::Arm => "32-bit Arm".to_owned(),
        object::Architecture::Aarch64 => "AArch64".to_owned(),
        object::Architecture::Riscv64 => "64-bit RISC-V".to_owned(),
        other => format!("{other:?}"),
    }
}

fn describe_unit(unit: &gimli::Unit<Reader<'_>>) -> String {
    let at = describe_unit_offset(&unit.header);
    unit.name.map_or_else(
        || format!("the unit at {at}"),
        |name| format!("the unit for {} at {at}", text(name)),
    )
}

fn describe_unit_offset(header: &gimli::UnitHeader<Reader<'_>>) -> String {
    format!("{}+{:#x}", header.section().name(), header.offset().0)
}

fn parse_object(data: &[u8]) -> std::result::Result<object::File<'_>, DwarfError> {
    let head_len = data.len().min(64);
    let head = data.get(..head_len).ok_or(DwarfError::NotElf)?;
    if head.starts_with(&object::elf::ELFMAG) {
        let length = data.len() as u64;
        return object::File::parse(data).map_err(|error| match elf_headers_end(head) {
            Some(described) if described > length => DwarfError::Truncated { described, length },
            _ => DwarfError::Object(error),
        });
    }
    if super::macho::is_macho_magic(head) {
        let slice = super::macho::extract_macho_slice(data)?;
        return object::File::parse(slice).map_err(DwarfError::Object);
    }
    Err(DwarfError::NotElf)
}

fn parse_object_ref<'data, R: object::ReadRef<'data>>(
    data: R,
    length: u64,
) -> std::result::Result<object::File<'data, super::macho::SliceRef<R>>, DwarfError> {
    let head_len = length.min(64);
    let head = data
        .read_bytes_at(0, head_len)
        .map_err(|()| DwarfError::NotElf)?;
    if head.starts_with(&object::elf::ELFMAG) {
        let slice = super::macho::SliceRef::new(data, 0, length);
        return object::File::parse(slice).map_err(|error| match elf_headers_end(head) {
            Some(described) if described > length => DwarfError::Truncated { described, length },
            _ => DwarfError::Object(error),
        });
    }
    if super::macho::is_macho_magic(head) {
        let (offset, size) = super::macho::extract_macho_slice_range(data, length)?;
        let slice = super::macho::SliceRef::new(data, offset, size);
        return object::File::parse(slice).map_err(DwarfError::Object);
    }
    Err(DwarfError::NotElf)
}

fn elf_headers_end(data: &[u8]) -> Option<u64> {
    let little = match data.get(5)? {
        1 => true,
        2 => false,
        _ => return None,
    };

    let (header, phoff, shoff, word, phentsize) = match data.get(4)? {
        1 => (52_usize, 0x1c, 0x20, 4, 0x2a),
        2 => (64, 0x20, 0x28, 8, 0x36),
        _ => return None,
    };

    if data.len() < header {
        return Some(header as u64);
    }

    let field = |at: usize, size: usize| -> Option<u64> {
        let bytes = data.get(at..at + size)?;
        let push = |value: u64, byte: &u8| value << 8 | u64::from(*byte);
        Some(if little {
            bytes.iter().rev().fold(0, push)
        } else {
            bytes.iter().fold(0, push)
        })
    };

    let table = |offset: usize, entry: usize| -> Option<u64> {
        let count = field(entry + 2, 2)?;
        if count == 0 {
            return Some(0);
        }

        field(offset, word)?.checked_add(field(entry, 2)?.checked_mul(count)?)
    };

    let program_headers = table(phoff, phentsize)?;
    let section_headers = table(shoff, phentsize + 4)?;
    Some((header as u64).max(program_headers).max(section_headers))
}

fn check_object<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> std::result::Result<(), DwarfError> {
    match object.kind() {
        object::ObjectKind::Relocatable if has_debug_relocations(object) => {
            return Err(DwarfError::Relocatable);
        }
        object::ObjectKind::Core => return Err(DwarfError::CoreDump),
        _ => {}
    }

    target_description(object).map(drop)
}

fn has_debug_relocations<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> bool {
    object.sections().any(|section| {
        section
            .name()
            .is_ok_and(|name| name.starts_with(".debug_") || name.starts_with("__debug_"))
            && section.relocations().next().is_some()
    })
}

type Reader<'data> = EndianSlice<'data, RunTimeEndian>;
type TypeSignatures = HashMap<gimli::DebugTypeSignature, DieKey>;

struct UnitCatalog<'data> {
    units: Units<'data>,
    type_signatures: TypeSignatures,
    code: CodeRanges,
}

#[expect(
    clippy::struct_field_names,
    reason = "the units are what the catalog lists"
)]
struct Units<'data> {
    units: Vec<gimli::Unit<Reader<'data>>>,

    starts: Vec<(usize, usize)>,

    supplementary_starts: Vec<(usize, usize)>,

    first_supplementary: usize,

    supplementary_programs: Vec<Option<Arc<LineProgram<'data>>>>,

    inherited_languages: Vec<Option<gimli::DwLang>>,

    /// Optional per-unit object group index when units come from independent
    /// Mach-O `N_OSO` `.o` files (keeps `DW_FORM_ref_addr` within the same `.o`).
    unit_groups: Vec<usize>,
}

/// Lazy raw-DIE cursor that skips unread attributes on advance.
///
/// Passes inspect each DIE's tag and depth via `next` and only call `decode`
/// for DIEs they care about, avoiding attribute decoding on irrelevant entries.
pub(super) struct DieWalk<'a, 'data> {
    raw: gimli::EntriesRaw<'a, Reader<'data>>,
    entry: gimli::DebuggingInformationEntry<Reader<'data>>,

    pending: Option<(&'a gimli::Abbreviation, WalkedDie)>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct WalkedDie {
    pub(super) depth: isize,
    pub(super) offset: gimli::UnitOffset,
    pub(super) tag: gimli::DwTag,
}

impl<'a, 'data> DieWalk<'a, 'data> {
    pub(super) fn new(unit: &'a gimli::Unit<Reader<'data>>) -> gimli::Result<Self> {
        Ok(Self {
            raw: unit.entries_raw(None)?,
            entry: gimli::DebuggingInformationEntry::null(),
            pending: None,
        })
    }

    pub(super) fn next(&mut self) -> gimli::Result<Option<WalkedDie>> {
        if let Some((abbreviation, _)) = self.pending.take() {
            self.raw.skip_attributes(abbreviation.attributes())?;
        }

        while !self.raw.is_empty() {
            let depth = self.raw.next_depth();
            let offset = self.raw.next_offset();
            if let Some(abbreviation) = self.raw.read_abbreviation()? {
                let die = WalkedDie {
                    depth,
                    offset,
                    tag: abbreviation.tag(),
                };

                self.pending = Some((abbreviation, die));
                return Ok(Some(die));
            }
        }

        Ok(None)
    }

    pub(super) fn decode(
        &mut self,
    ) -> gimli::Result<&gimli::DebuggingInformationEntry<Reader<'data>>> {
        let Some((abbreviation, die)) = self.pending.take() else {
            return Err(gimli::Error::NoEntryAtGivenOffset(
                self.entry.offset.0 as u64,
            ));
        };

        self.entry.tag = abbreviation.tag();
        self.entry.has_children = abbreviation.has_children();
        self.entry.offset = die.offset;
        self.entry.depth = die.depth;
        self.raw
            .read_attributes(abbreviation.attributes(), &mut self.entry.attrs)?;
        Ok(&self.entry)
    }
}

type LineProgram<'data> = gimli::IncompleteLineProgram<Reader<'data>>;

type ProgramKey<'data> = (usize, u8, Option<&'data [u8]>, Option<&'data [u8]>);

type Programs<'data> = std::sync::Mutex<HashMap<ProgramKey<'data>, Arc<LineProgram<'data>>>>;

fn shared_program<'data>(
    dwarf: &gimli::Dwarf<Reader<'data>>,
    unit: &gimli::Unit<Reader<'data>>,
    offset: gimli::DebugLineOffset,
    programs: &Programs<'data>,
) -> gimli::Result<Arc<LineProgram<'data>>> {
    let address_size = unit.header.address_size();
    let key = (
        offset.0,
        address_size,
        unit.comp_dir.map(|path| path.slice()),
        unit.name.map(|name| name.slice()),
    );
    let cached = programs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&key)
        .cloned();
    if let Some(program) = cached {
        return Ok(program);
    }

    let program = Arc::new(dwarf.debug_line.program(
        offset,
        address_size,
        unit.comp_dir,
        unit.name,
    )?);
    Ok(programs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(key)
        .or_insert(program)
        .clone())
}

pub(super) struct UnitRootAttrs<'data> {
    pub(super) has_root: bool,
    pub(super) name: Option<gimli::AttributeValue<Reader<'data>>>,
    pub(super) comp_dir: Option<gimli::AttributeValue<Reader<'data>>>,
    pub(super) stmt_list: Option<gimli::AttributeValue<Reader<'data>>>,
}

pub(super) fn parse_unit_skeleton<'data>(
    dwarf: &gimli::Dwarf<Reader<'data>>,
    header: gimli::UnitHeader<Reader<'data>>,
) -> gimli::Result<(gimli::Unit<Reader<'data>>, UnitRootAttrs<'data>)> {
    let abbreviations = dwarf.abbreviations(&header)?;
    let mut unit = gimli::Unit {
        abbreviations,
        name: None,
        comp_dir: None,
        low_pc: 0,
        str_offsets_base: gimli::DebugStrOffsetsBase::default_for_encoding_and_file(
            header.encoding(),
            dwarf.file_type,
        ),
        addr_base: gimli::DebugAddrBase(0),
        loclists_base: gimli::DebugLocListsBase::default_for_encoding_and_file(
            header.encoding(),
            dwarf.file_type,
        ),
        rnglists_base: gimli::DebugRngListsBase::default_for_encoding_and_file(
            header.encoding(),
            dwarf.file_type,
        ),
        line_program: None,
        dwo_id: match header.type_() {
            gimli::UnitType::Skeleton(dwo_id) | gimli::UnitType::SplitCompilation(dwo_id) => {
                Some(dwo_id)
            }
            _ => None,
        },
        header,
    };

    let mut attrs = UnitRootAttrs {
        has_root: false,
        name: None,
        comp_dir: None,
        stmt_list: None,
    };
    let mut low_pc = None;
    let mut entries = unit.header.entries(&unit.abbreviations);
    if entries.next_dfs()?.is_some()
        && let Some(root) = entries.current()
    {
        attrs.has_root = true;
        for attribute in root.attrs() {
            match (attribute.name(), attribute.value()) {
                (gimli::DW_AT_name, value) => attrs.name = Some(value),
                (gimli::DW_AT_comp_dir, value) => attrs.comp_dir = Some(value),
                (gimli::DW_AT_low_pc, value) => low_pc = Some(value),
                (gimli::DW_AT_stmt_list, value) => attrs.stmt_list = Some(value),
                (
                    gimli::DW_AT_str_offsets_base,
                    gimli::AttributeValue::DebugStrOffsetsBase(base),
                ) => unit.str_offsets_base = base,
                (gimli::DW_AT_str_offsets_base, gimli::AttributeValue::SecOffset(base)) => {
                    unit.str_offsets_base = gimli::DebugStrOffsetsBase(base);
                }
                (
                    gimli::DW_AT_addr_base | gimli::DW_AT_GNU_addr_base,
                    gimli::AttributeValue::DebugAddrBase(base),
                ) => unit.addr_base = base,
                (
                    gimli::DW_AT_addr_base | gimli::DW_AT_GNU_addr_base,
                    gimli::AttributeValue::SecOffset(base),
                ) => unit.addr_base = gimli::DebugAddrBase(base),
                (gimli::DW_AT_loclists_base, gimli::AttributeValue::DebugLocListsBase(base)) => {
                    unit.loclists_base = base;
                }
                (
                    gimli::DW_AT_rnglists_base | gimli::DW_AT_GNU_ranges_base,
                    gimli::AttributeValue::DebugRngListsBase(base),
                ) => unit.rnglists_base = base,
                (
                    gimli::DW_AT_rnglists_base | gimli::DW_AT_GNU_ranges_base,
                    gimli::AttributeValue::SecOffset(base),
                ) => unit.rnglists_base = gimli::DebugRngListsBase(base),
                (gimli::DW_AT_GNU_dwo_id, gimli::AttributeValue::DwoId(dwo_id))
                    if unit.dwo_id.is_none() =>
                {
                    unit.dwo_id = Some(dwo_id);
                }
                _ => {}
            }
        }
    }

    if let Some(value) = low_pc
        && let Some(address) = dwarf.attr_address(&unit, value)?
    {
        unit.low_pc = address;
    }

    Ok((unit, attrs))
}

fn supplementary_unit<'data>(
    dwarf: &gimli::Dwarf<Reader<'data>>,
    header: gimli::UnitHeader<Reader<'data>>,
    programs: &Programs<'data>,
) -> gimli::Result<(gimli::Unit<Reader<'data>>, Option<Arc<LineProgram<'data>>>)> {
    let (mut unit, attrs) = parse_unit_skeleton(dwarf, header)?;
    if !attrs.has_root {
        return Err(gimli::Error::MissingUnitDie);
    }
    unit.name = attrs
        .name
        .and_then(|value| dwarf.attr_string(&unit, value).ok());
    unit.comp_dir = attrs
        .comp_dir
        .and_then(|value| dwarf.attr_string(&unit, value).ok());
    let shared = match attrs.stmt_list {
        Some(gimli::AttributeValue::DebugLineRef(offset)) => {
            Some(shared_program(dwarf, &unit, offset, programs)?)
        }
        _ => None,
    };

    Ok((unit, shared))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Outward {
    Own(gimli::DebugInfoOffset),
    Supplementary(gimli::DebugInfoOffset),
}

impl<'data> Units<'data> {
    #[cfg(test)]
    fn new(units: Vec<gimli::Unit<Reader<'data>>>) -> Self {
        Self::catalog(units, 0)
    }

    fn load(
        dwarf: &DwarfSet<'data>,
        mut units: Vec<gimli::Unit<Reader<'data>>>,
    ) -> std::result::Result<Self, DwarfError> {
        let partial = units.iter().any(is_partial_unit);
        let Some(supplementary) = dwarf.sup() else {
            if !partial {
                let count = units.len();
                return Ok(Self::catalog(units, count));
            }

            let outward = first_error(units.par_iter().map(outward_references).collect())?;
            let count = units.len();
            let mut this = Self::catalog(units, count);
            this.inherit(&outward);
            return Ok(this);
        };

        let mut headers = Vec::new();
        let mut unit_headers = supplementary.units();
        while let Some(header) = unit_headers.next()? {
            headers.push(header);
        }

        let header_at = |offset: gimli::DebugInfoOffset| {
            let after = headers.partition_point(|header| {
                header
                    .debug_info_offset()
                    .is_some_and(|start| start.0 <= offset.0)
            });
            let index = after.checked_sub(1)?;
            let header = *headers.get(index)?;
            let start = header.debug_info_offset()?.0;
            (offset.0 - start < header.length_including_self()).then_some((index, header))
        };

        let mut outward = first_error(units.par_iter().map(outward_references).collect())?;
        let mut reached = vec![false; headers.len()];
        let mut wave = Vec::new();
        let mut reach = |references: &[Outward], within_supplementary: bool, wave: &mut Vec<_>| {
            for reference in references {
                let offset = match *reference {
                    Outward::Supplementary(offset) => offset,
                    Outward::Own(offset) if within_supplementary => offset,
                    Outward::Own(_) => continue,
                };

                if let Some((index, header)) = header_at(offset)
                    && reached
                        .get_mut(index)
                        .is_some_and(|seen| !std::mem::replace(seen, true))
                {
                    wave.push((index, header));
                }
            }
        };

        for references in &outward {
            reach(references, false, &mut wave);
        }

        let mut supplementary_units = Vec::new();
        let programs = std::sync::Mutex::new(HashMap::new());

        while !wave.is_empty() {
            let loaded = first_error(
                std::mem::take(&mut wave)
                    .into_par_iter()
                    .map(|(index, header)| {
                        let (unit, program) = supplementary_unit(supplementary, header, &programs)?;
                        let references = outward_references(&unit)?;
                        Ok::<_, DwarfError>((index, unit, program, references))
                    })
                    .collect(),
            )?;
            for (index, unit, program, references) in loaded {
                reach(&references, true, &mut wave);
                supplementary_units.push((index, unit, program, references));
            }
        }

        supplementary_units.sort_unstable_by_key(|(index, ..)| *index);
        let first_supplementary = units.len();
        let mut supplementary_programs = Vec::with_capacity(supplementary_units.len());

        for (_, unit, program, references) in supplementary_units {
            units.push(unit);
            supplementary_programs.push(program);

            outward.push(
                references
                    .into_iter()
                    .filter_map(|reference| match reference {
                        Outward::Own(offset) => Some(Outward::Supplementary(offset)),
                        Outward::Supplementary(_) => None,
                    })
                    .collect(),
            );
        }

        let mut this = Self::catalog(units, first_supplementary);
        this.supplementary_programs = supplementary_programs;
        this.inherit(&outward);
        Ok(this)
    }

    fn catalog(units: Vec<gimli::Unit<Reader<'data>>>, first_supplementary: usize) -> Self {
        let starts_of = |supplementary: bool| {
            let mut starts = units
                .iter()
                .enumerate()
                .filter(|(index, _)| (*index >= first_supplementary) == supplementary)
                .filter(|(_, unit)| unit.dwo_id.is_none())
                .filter_map(|(index, unit)| Some((unit.header.debug_info_offset()?.0, index)))
                .collect::<Vec<_>>();
            starts.sort_unstable();
            starts
        };

        Self {
            starts: starts_of(false),
            supplementary_starts: starts_of(true),
            units,
            first_supplementary,
            supplementary_programs: Vec::new(),
            inherited_languages: Vec::new(),
            unit_groups: Vec::new(),
        }
    }

    fn with_groups(mut self, unit_groups: Vec<usize>) -> Self {
        self.unit_groups = unit_groups;
        self
    }

    fn group_of(&self, unit_index: usize) -> Option<usize> {
        self.unit_groups.get(unit_index).copied()
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "every index is a unit's: below `count`, the length of each table here"
    )]
    fn inherit(&mut self, outward: &[Vec<Outward>]) {
        let count = self.units.len();
        debug_assert_eq!(
            outward.len(),
            count,
            "the outward references are of {} units, but the catalog has {count}",
            outward.len(),
        );
        let mut referrers = vec![Vec::new(); count];
        for (referrer, references) in outward.iter().enumerate() {
            for &reference in references {
                let target = match reference {
                    Outward::Own(offset) => self.containing_from(referrer, offset, false),
                    Outward::Supplementary(offset) => self.containing(offset, true),
                };

                if let Some(target) = target
                    && target.unit != referrer
                    && referrers[target.unit].last() != Some(&referrer)
                {
                    referrers[target.unit].push(referrer);
                }
            }
        }

        let mut languages = self
            .units
            .iter()
            .map(|unit| {
                let mut entries = unit.entries();
                match entries
                    .next_dfs()
                    .ok()
                    .flatten()?
                    .attr_value(gimli::DW_AT_language)
                {
                    Some(gimli::AttributeValue::Language(language)) => Some(language),
                    _ => None,
                }
            })
            .collect::<Vec<_>>();
        let mut inherited = vec![None; count];
        let mut language_settled = languages.iter().map(Option::is_some).collect::<Vec<_>>();
        let mut directory_settled = self
            .units
            .iter()
            .map(|unit| unit.comp_dir.is_some())
            .collect::<Vec<_>>();

        loop {
            let mut round = Vec::new();
            for unit in 0..count {
                let settled =
                    |settled: &[bool]| referrers[unit].iter().any(|&referrer| settled[referrer]);
                let language = (!language_settled[unit] && settled(&language_settled)).then(|| {
                    agreed(
                        referrers[unit]
                            .iter()
                            .filter(|&&referrer| language_settled[referrer])
                            .map(|&referrer| languages[referrer]),
                    )
                });
                let directory =
                    (!directory_settled[unit] && settled(&directory_settled)).then(|| {
                        agreed(
                            referrers[unit]
                                .iter()
                                .filter(|&&referrer| directory_settled[referrer])
                                .map(|&referrer| self.units[referrer].comp_dir),
                        )
                    });
                if language.is_some() || directory.is_some() {
                    round.push((unit, language, directory));
                }
            }

            if round.is_empty() {
                break;
            }

            for (unit, language, directory) in round {
                if let Some(language) = language {
                    languages[unit] = language;
                    inherited[unit] = language;
                    language_settled[unit] = true;
                }

                if let Some(directory) = directory {
                    self.units[unit].comp_dir = directory;
                    directory_settled[unit] = true;
                }
            }
        }

        self.inherited_languages = inherited;
    }

    fn containing(&self, offset: gimli::DebugInfoOffset, supplementary: bool) -> Option<DieKey> {
        let starts = if supplementary {
            &self.supplementary_starts
        } else {
            &self.starts
        };

        let after = starts.partition_point(|(start, _)| *start <= offset.0);
        let (_, unit) = *starts.get(after.checked_sub(1)?)?;
        let within = offset.to_unit_offset(&self.units.get(unit)?.header)?;
        Some(DieKey {
            unit,
            offset: within.0,
        })
    }

    fn containing_from(
        &self,
        from_unit: usize,
        offset: gimli::DebugInfoOffset,
        supplementary: bool,
    ) -> Option<DieKey> {
        if supplementary || self.unit_groups.is_empty() {
            return self.containing(offset, supplementary);
        }
        let group = self.group_of(from_unit)?;
        for (index, unit) in self.units.iter().enumerate() {
            if self.group_of(index) != Some(group) {
                continue;
            }
            if let Some(within) = offset.to_unit_offset(&unit.header) {
                return Some(DieKey {
                    unit: index,
                    offset: within.0,
                });
            }
        }
        None
    }

    fn unit(&self, index: usize) -> std::result::Result<&gimli::Unit<Reader<'data>>, DwarfError> {
        self.units
            .get(index)
            .ok_or(DwarfError::Internal("a unit index is outside the catalog"))
    }

    fn line_program<'u>(
        &'u self,
        unit: &'u gimli::Unit<Reader<'data>>,
    ) -> Option<&'u LineProgram<'data>> {
        if let Some(program) = &unit.line_program {
            return Some(program);
        }

        let start = unit.header.debug_info_offset()?.0;
        let found = self
            .supplementary_starts
            .binary_search_by_key(&start, |(start, _)| *start)
            .ok()?;
        let (_, index) = *self.supplementary_starts.get(found)?;
        if !std::ptr::eq(self.units.get(index)?, unit) {
            return None;
        }

        self.supplementary_programs
            .get(index.checked_sub(self.first_supplementary)?)?
            .as_deref()
    }

    const fn is_supplementary(&self, index: usize) -> bool {
        index >= self.first_supplementary
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "`parents` has one entry per unit, and holds only unit indexes"
    )]
    fn groups(&self) -> std::result::Result<Vec<usize>, DwarfError> {
        let outward = first_error(self.units.par_iter().map(outward_references).collect())?;
        let mut parents = (0..self.units.len()).collect::<Vec<_>>();
        let root = |parents: &mut Vec<usize>, mut unit: usize| {
            while parents[unit] != unit {
                parents[unit] = parents[parents[unit]];
                unit = parents[unit];
            }

            unit
        };

        for (unit, references) in outward.iter().enumerate() {
            for &reference in references {
                let target = match reference {
                    Outward::Own(offset) => {
                        self.containing_from(unit, offset, self.is_supplementary(unit))
                    }
                    Outward::Supplementary(offset) => self.containing(offset, true),
                };

                if let Some(target) = target {
                    let (from, to) = (root(&mut parents, unit), root(&mut parents, target.unit));
                    parents[from.max(to)] = from.min(to);
                }
            }
        }

        Ok((0..self.units.len())
            .map(|unit| root(&mut parents, unit))
            .collect())
    }

    fn inherited_language(&self, index: usize) -> Option<gimli::DwLang> {
        self.inherited_languages.get(index).copied().flatten()
    }

    fn debug_info_offset(&self, key: DieKey) -> Option<u64> {
        if self.is_supplementary(key.unit) {
            return None;
        }

        gimli::UnitOffset(key.offset)
            .to_debug_info_offset(&self.units.get(key.unit)?.header)
            .map(|offset| offset.0 as u64)
    }
}

fn is_partial_unit(unit: &gimli::Unit<Reader<'_>>) -> bool {
    matches!(unit.header.type_(), gimli::UnitType::Partial)
        || unit
            .entries_raw(None)
            .and_then(|mut entries| entries.read_abbreviation())
            .ok()
            .flatten()
            .is_some_and(|root| root.tag() == gimli::DW_TAG_partial_unit)
}

fn outward_references(
    unit: &gimli::Unit<Reader<'_>>,
) -> std::result::Result<Vec<Outward>, DwarfError> {
    let mut references = Vec::new();
    let mut entries = unit.entries();

    while let Some(entry) = entries.next_dfs()? {
        references.extend(
            entry
                .attrs()
                .iter()
                .filter_map(|attribute| match attribute.value() {
                    gimli::AttributeValue::DebugInfoRef(offset) => Some(Outward::Own(offset)),
                    gimli::AttributeValue::DebugInfoRefSup(offset) => {
                        Some(Outward::Supplementary(offset))
                    }
                    _ => None,
                }),
        );
    }

    references.sort_unstable();
    references.dedup();
    Ok(references)
}

fn unit_dwarf<'a, 'data>(
    dwarf: &'a DwarfSet<'data>,
    unit: &gimli::Unit<Reader<'data>>,
) -> &'a gimli::Dwarf<Reader<'data>> {
    use gimli::Section as _;
    if let Some(split) = dwarf.split_of(unit) {
        return split;
    }
    let dwarf = dwarf.main();
    let Some(supplementary) = dwarf.sup() else {
        return dwarf;
    };

    let section = supplementary.debug_info.reader().slice().as_ptr_range();
    let held = unit
        .header
        .range_from(unit.header.root_offset()..)
        .is_ok_and(|entries| section.contains(&entries.slice().as_ptr()));

    if held { supplementary } else { dwarf }
}

fn agreed<T: PartialEq>(values: impl Iterator<Item = Option<T>>) -> Option<T> {
    let mut agreed = None;
    for value in values.flatten() {
        match &agreed {
            None => agreed = Some(value),
            Some(known) if *known == value => {}
            Some(_) => return None,
        }
    }

    agreed
}

impl<'data> std::ops::Deref for Units<'data> {
    type Target = [gimli::Unit<Reader<'data>>];

    fn deref(&self) -> &Self::Target {
        &self.units
    }
}

struct CodeRanges(Vec<AddressRange<ImageAddress>>);

impl CodeRanges {
    fn contains(&self, range: AddressRange<ImageAddress>) -> bool {
        self.0
            .iter()
            .any(|code| code.start <= range.start && range.end <= code.end)
    }

    fn contains_address(&self, address: ImageAddress) -> bool {
        self.0.iter().any(|code| code.contains(address))
    }
}

fn die_code_ranges<'data>(
    dwarf: &DwarfSet<'data>,
    unit: &gimli::Unit<Reader<'data>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    code: &CodeRanges,
) -> std::result::Result<Vec<AddressRange<ImageAddress>>, DwarfError> {
    let mut ranges = Vec::new();
    if entry.attr_value(gimli::DW_AT_ranges).is_some() {
        let mut list = unit_dwarf(dwarf, unit).die_ranges(unit, entry)?;
        while let Some(range) = list.next()? {
            if let Some(range) = dwarf.linked(unit, range) {
                ranges.push((range.begin, Some(range.end)));
            }
        }
    } else if let (Some(low), Some(high)) = (
        entry.attr_value(gimli::DW_AT_low_pc),
        entry.attr_value(gimli::DW_AT_high_pc),
    ) && let Some(begin) = unit_dwarf(dwarf, unit).attr_address(unit, low)?
    {
        let end = unit_dwarf(dwarf, unit)
            .attr_address(unit, high)?
            .or_else(|| high.udata_value().and_then(|size| begin.checked_add(size)));
        ranges.push((begin, end));
    }

    Ok(ranges
        .into_iter()
        .filter_map(|(begin, end)| {
            let range = AddressRange {
                start: ImageAddress::new(begin),
                end: ImageAddress::new(end?),
            };

            (range.start < range.end && code.contains(range)).then_some(range)
        })
        .collect())
}

mod budget;
use budget::LoadLimits;
pub(in crate::debug_info) mod debug_map;
mod lazy_unwind;
mod split;
pub(in crate::debug_info) use split::DwarfSet;
mod symbolize;
pub use symbolize::{SymbolizedModule, symbolize_bytes, symbolize_file};
mod symbolize_bfs;
mod symbolize_index;
mod symbolize_intervals;
pub(super) mod variables;

pub(in crate::debug_info) use variables::{PathStep, array_byte_offset};

pub(super) fn fuzz_load(data: &[u8]) {
    let _ = load_bytes(
        Path::new("fuzz.elf"),
        data,
        microscope_core::ModuleImageId::new(1),
        &super::DebugFileSearch::default(),
    );
}

pub(in crate::debug_info) fn fuzz_debug_map(data: &[u8]) {
    debug_map::fuzz_debug_map(data);
}

struct DwarfUnwindInfo {
    tables: Arc<crate::image::Image>,
    path: Arc<PathBuf>,

    go: std::sync::OnceLock<Option<super::gopclntab::GoUnwind>>,

    rows: std::sync::Mutex<HashMap<(bool, u64), Arc<FrameRow>>>,
    lazy_proved: std::sync::OnceLock<Option<lazy_unwind::LazyProved>>,
}

pub fn load(
    path: &Path,
    image_id: microscope_core::ModuleImageId,
    search: &super::DebugFileSearch,
) -> Result<DebugInfo> {
    let _load = microscope_infra::span!("load", "{}", path.display());
    let phase = microscope_infra::span!("read");
    let (data, _) = crate::image::backing::read_input(path)?;
    microscope_infra::count!("input_bytes", data.len());
    drop(phase);

    load_bytes_on_pool(
        path,
        &data,
        image_id,
        search,
        crate::cache::current(),
        false,
    )
}

pub fn load_bytes(
    path: &Path,
    data: &[u8],
    image_id: microscope_core::ModuleImageId,
    search: &super::DebugFileSearch,
) -> Result<DebugInfo> {
    let _load = microscope_infra::span!("load", "{}", path.display());
    load_bytes_on_pool(path, data, image_id, search, crate::cache::current(), false)
}

pub(super) fn is_runtime_binary<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    extensions: &[Arc<dyn crate::extension::ImageExtension>],
) -> bool {
    super::gopclntab::may_have_table(object)
        || extensions.iter().any(|ext| ext.is_runtime_binary(object))
}

pub fn load_profile_bytes(
    path: &Path,
    data: &[u8],
    image_id: microscope_core::ModuleImageId,
    search: &super::DebugFileSearch,
) -> Result<(DebugInfo, bool)> {
    let _load = microscope_infra::span!("load", "{}", path.display());
    let object = parse_object(data).map_err(Error::debug_info)?;
    if is_runtime_binary(&object, search.extensions()) {
        return load_bytes(path, data, image_id, search).map(|info| (info, false));
    }
    let cache = crate::cache::current();
    alone(path, data.len() as u64, LoadKind::Profile, cache, || {
        microscope_infra::pool::install(|| {
            load_debug_info_kind(
                path,
                data,
                image_id,
                search,
                LoadLimits::default(),
                cache,
                LoadKind::Profile,
            )
        })
    })
    .map_err(Error::debug_info)?
    .map(|(info, _)| (info, true))
    .map_err(Error::debug_info)
}

#[inline]
pub(super) fn pcs_in_range(pcs: &[ImageAddress], start: u64, end: u64) -> std::ops::Range<usize> {
    if start >= end {
        return 0..0;
    }
    let lo = pcs.partition_point(|pc| pc.get() < start);
    let hi = pcs.partition_point(|pc| pc.get() < end);
    lo..hi
}

#[inline]
pub(super) fn any_pc_in_range(pcs: &[ImageAddress], start: u64, end: u64) -> bool {
    if start >= end {
        return false;
    }
    let idx = pcs.partition_point(|pc| pc.get() < start);
    pcs.get(idx).is_some_and(|pc| pc.get() < end)
}

pub(super) fn endian_of<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> RunTimeEndian {
    if object.is_little_endian() {
        RunTimeEndian::Little
    } else {
        RunTimeEndian::Big
    }
}

pub(super) fn resolve_supplementary<'data, R: object::ReadRef<'data>>(
    path: &Path,
    object: &object::File<'data, R>,
    separate: Option<&super::separate::DebugFile>,
    search: &super::DebugFileSearch,
) -> Supplementary {
    separate.map_or_else(
        || search.supplementary(path, object),
        |file| {
            parse_object(file.data.as_slice()).map_or(Supplementary::None, |debug| {
                search.supplementary(&file.path, &debug)
            })
        },
    )
}

pub(super) fn push_debug_file_inputs<'a>(
    inputs: &mut Vec<&'a [u8]>,
    separate: Option<&'a super::separate::DebugFile>,
    rejected: Option<&'a (super::separate::DebugFile, String)>,
    supplementary: Option<&'a Supplementary>,
) {
    inputs.extend(separate.map(|file| file.data.as_slice()));
    inputs.extend(rejected.map(|(file, _)| file.data.as_slice()));
    if let Some(Supplementary::Found(file)) = supplementary {
        inputs.push(file.data.as_slice());
    }
}

pub(super) fn make_binding(
    path: &Path,
    separate: Option<&super::separate::DebugFile>,
    rejected: Option<&(super::separate::DebugFile, String)>,
    id: microscope_core::ModuleImageId,
) -> Binding {
    Binding {
        path: Arc::new(path.to_owned()),
        debug_path: separate
            .or_else(|| rejected.map(|(file, _)| file))
            .map(|file| Arc::new(file.path.clone())),
        id,
    }
}

pub(super) fn lookup_cached_image(
    cache: &crate::cache::ImageCache,
    key: crate::cache::Key,
    path: &Path,
    binding: &Binding,
) -> (Option<DebugInfo>, CacheOutcome) {
    match cache.get(key) {
        crate::cache::Lookup::Hit { image, stamp } => match bind(binding, image, None) {
            Ok(info) => {
                microscope_infra::count!("cache_hits", 1);
                (Some(info), CacheOutcome::Hit)
            }
            Err(error) => {
                crate::cache::report(format_args!("{key} for {}: {error}", path.display()));
                cache.discard(key, &stamp);
                (None, CacheOutcome::Corrupt)
            }
        },
        crate::cache::Lookup::Corrupt(error) => {
            crate::cache::report(format_args!("{key} for {}: {error}", path.display()));
            (None, CacheOutcome::Corrupt)
        }
        crate::cache::Lookup::Miss => (None, CacheOutcome::Miss),
    }
}

fn try_profile_cache_hit(
    cache: &crate::cache::ImageCache,
    path: &Path,
    digest: &[u8; 16],
    image_id: microscope_core::ModuleImageId,
    found: &super::separate::Search,
    search: &super::DebugFileSearch,
) -> Option<DebugInfo> {
    let separate = found.found.as_ref();
    let rejected = found.rejected.as_ref();
    let binding = make_binding(path, separate, rejected, image_id);
    let key = profile_cache_key(digest, separate, rejected, search.extensions());
    lookup_cached_image(cache, key, path, &binding).0
}

/// Loads a recording-time profile image directly from an open file via `pread`.
///
/// On a warm `.image` cache hit, returns the cached mmap'd image without ever
/// reading `.symtab`/`.dynsym` or the full ELF into heap memory.
pub fn load_profile_file(
    path: &Path,
    file: &std::fs::File,
    len: u64,
    digest: [u8; 16],
    image_id: microscope_core::ModuleImageId,
    search: &super::DebugFileSearch,
) -> Result<(DebugInfo, bool)> {
    let _load = microscope_infra::span!("load", "{}", path.display());
    let cache = crate::cache::current();

    // Fast path for ELF executables/shared objects: parse only headers (~4 KiB)
    // and probe `LoadKind::Profile` cache before touching `.symtab`/`.strtab`.
    // Runtime binaries are never cached under `LoadKind::Profile`.
    let header_cache = super::elf_file::read_cache(file, len);
    if let Some(cache) = cache
        && let Some(meta) = super::elf::parse_elf_header_meta(&header_cache)
        && meta.is_executable_or_shared
        && matches!(
            meta.architecture,
            object::Architecture::X86_64 | object::Architecture::Aarch64
        )
    {
        let found = search.find_elf_meta(path, &meta);
        if let Some(info) = try_profile_cache_hit(cache, path, &digest, image_id, &found, search) {
            return Ok((info, true));
        }
    }

    let (runtime, found) = {
        let object = parse_object_ref(&header_cache, len).map_err(Error::debug_info)?;
        check_object(&object).map_err(Error::debug_info)?;
        let runtime = is_runtime_binary(&object, search.extensions());
        let found = if runtime {
            super::separate::Search::default()
        } else {
            search.find(path, &object)
        };
        (runtime, found)
    };
    drop(header_cache);

    if runtime {
        let data = super::elf_file::map_or_read(file, len).map_err(Error::debug_info)?;
        return load_bytes(path, &data, image_id, search).map(|info| (info, false));
    }

    alone(path, len, LoadKind::Profile, cache, || {
        if let Some(cache) = cache
            && let Some(info) =
                try_profile_cache_hit(cache, path, &digest, image_id, &found, search)
        {
            return Ok((info, true));
        }
        drop(found);
        let data = super::elf_file::map_or_read(file, len).map_err(Error::debug_info)?;
        microscope_infra::pool::install(|| {
            load_debug_info_kind(
                path,
                &data,
                image_id,
                search,
                LoadLimits::default(),
                cache,
                LoadKind::Profile,
            )
        })
        .map_err(Error::debug_info)?
        .map(|(info, _)| (info, true))
        .map_err(Error::debug_info)
    })
}

pub fn load_transient_bytes(
    path: &Path,
    data: &[u8],
    image_id: microscope_core::ModuleImageId,
) -> Result<DebugInfo> {
    let _load = microscope_infra::span!("load", "{}", path.display());
    let search = super::DebugFileSearch::default();
    load_bytes_on_pool(path, data, image_id, &search, None, true)
}

fn load_bytes_on_pool(
    path: &Path,
    data: &[u8],
    image_id: microscope_core::ModuleImageId,
    search: &super::DebugFileSearch,
    cache: Option<&crate::cache::ImageCache>,
    transient: bool,
) -> Result<DebugInfo> {
    let load = || load_debug_info(path, data, image_id, search, LoadLimits::default(), cache);
    if transient {
        microscope_infra::pool::install_small(load)
    } else {
        alone(path, data.len() as u64, LoadKind::Full, cache, || {
            microscope_infra::pool::install(load)
        })
    }
    .map_err(Error::debug_info)?
    .map(|(info, _)| info)
    .map_err(|error| match error {
        DwarfError::Object(_)
        | DwarfError::NotElf
        | DwarfError::MachoSlice(_)
        | DwarfError::Truncated { .. }
        | DwarfError::Relocatable
        | DwarfError::CoreDump
        | DwarfError::UnsupportedArchitecture(_) => {
            Error::UnsupportedFile(error.to_string().into())
        }
        error => Error::debug_info(error),
    })
}

fn alone<T>(
    path: &Path,
    len: u64,
    kind: LoadKind,
    cache: Option<&crate::cache::ImageCache>,
    load: impl FnOnce() -> T,
) -> T {
    match cache {
        Some(cache) if rayon::current_thread_index().is_none() => {
            cache.load_alone(path, len, kind == LoadKind::Full, load)
        }
        _ => load(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CacheOutcome {
    Off,

    Hit,

    Miss,

    Corrupt,
}

fn load_debug_info(
    path: &Path,
    data: &[u8],
    image_id: microscope_core::ModuleImageId,
    search: &super::DebugFileSearch,
    limits: LoadLimits,
    cache: Option<&crate::cache::ImageCache>,
) -> std::result::Result<(DebugInfo, CacheOutcome), DwarfError> {
    load_debug_info_kind(path, data, image_id, search, limits, cache, LoadKind::Full)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoadKind {
    Full,
    Profile,
}

fn load_debug_info_kind(
    path: &Path,
    data: &[u8],
    image_id: microscope_core::ModuleImageId,
    search: &super::DebugFileSearch,
    limits: LoadLimits,
    cache: Option<&crate::cache::ImageCache>,
    kind: LoadKind,
) -> std::result::Result<(DebugInfo, CacheOutcome), DwarfError> {
    let object = parse_object(data)?;
    check_object(&object)?;
    let phase = microscope_infra::span!("separate_debug_file");
    let super::separate::Search {
        found: separate,
        rejected,
    } = search.find(path, &object);

    let supplementary = if kind == LoadKind::Profile {
        Supplementary::None
    } else {
        resolve_supplementary(path, &object, separate.as_ref(), search)
    };
    drop(phase);
    let binding = make_binding(path, separate.as_ref(), rejected.as_ref(), image_id);

    let built =
        |tables, unkept| bind(&binding, Arc::new(tables), unkept).map_err(DwarfError::Binding);
    let read = |separate: Option<&super::separate::DebugFile>, supplementary: &Supplementary| {
        let rejected = rejected
            .as_ref()
            .map(|(file, reason)| (file, Arc::<str>::from(reason.as_str())));
        read_debug_info(
            path,
            data,
            separate,
            rejected.as_ref(),
            supplementary,
            limits,
            kind,
            search.extensions(),
        )
    };

    let Some(cache) = cache else {
        let read = read(separate.as_ref(), &supplementary)?;

        drop((separate, supplementary, rejected));
        return Ok((built(read.seal()?, None)?, CacheOutcome::Off));
    };

    let phase = microscope_infra::span!("cache.read");
    let key = cache_key_for(
        path,
        data,
        separate.as_ref(),
        rejected.as_ref(),
        &supplementary,
        kind,
        search.extensions(),
    );
    let outcome = match lookup_cached_image(cache, key, path, &binding) {
        (Some(info), outcome) => return Ok((info, outcome)),
        (None, outcome) => outcome,
    };

    drop(phase);
    microscope_infra::count!("cache_misses", 1);
    let read = read(separate.as_ref(), &supplementary)?;
    drop((separate, supplementary, rejected));
    let tables = read.seal()?;
    let phase = microscope_infra::span!("cache.write");
    let (image, unkept) = cache_and_map(cache, key, path, tables);
    drop(phase);
    Ok((
        bind(&binding, image, unkept).map_err(DwarfError::Binding)?,
        outcome,
    ))
}

fn profile_cache_key(
    digest: &[u8; 16],
    separate: Option<&super::separate::DebugFile>,
    rejected: Option<&(super::separate::DebugFile, String)>,
    extensions: &[Arc<dyn crate::extension::ImageExtension>],
) -> crate::cache::Key {
    let mut inputs: Vec<&[u8]> = vec![b"native-recording-without-unit-dwarf-v2", digest.as_slice()];
    push_debug_file_inputs(&mut inputs, separate, rejected, None);
    crate::cache::Key::of_with_extensions(&inputs, extensions)
}

#[cfg(test)]
mod cache_tests;
mod functions;
mod lines;
mod load;
#[cfg(test)]
mod tests;
mod unwind;
mod unwind_eval;

#[cfg(test)]
use functions::collect_unit_functions_for_pcs;
use functions::{
    DieKey, DieMap, FunctionMetadata, RawFunction, RawFunctionKind, RawFunctions, UnitFiles,
    UnitFunctions, link_bodies_by_name, load_function_metadata, load_function_metadata_with_mode,
    own_name,
};
pub use lines::code_bytes;
pub(in crate::debug_info) use lines::target_description;
use lines::{
    Futures, ObjectCode, collect_targeted_unit_dies, containing_instance, decode_resume_points,
    definition_of, die_reference, die_reference_with_signatures, future_of, load_lines_remapped,
    raw_function, raw_function_with_ranges, refine_proved_prologue_entries, skip_zig_header_lines,
    source_path, str_attribute, string_attribute, text, unit_language,
};
#[cfg(test)]
use lines::{first_distinct_source_statement, load_lines};
use load::{
    Sections, cache_and_map, cache_key_for, dwarf_sections_from_map, first_error, is_type_unit,
    load_sections, load_unit_lines, merge_unit_lines, read_debug_info, split_units, unit_end,
    unit_failure,
};
pub(in crate::debug_info) use load::{bind, image_address_range, no_variables};
use unwind::FrameRow;
pub(in crate::debug_info) use unwind::load_unwind_info;
#[cfg(test)]
use unwind::{
    RuleContext, UnwindSections, evaluate_unwind_expression, fde_index, restored_returns,
    unwind_from_section,
};
