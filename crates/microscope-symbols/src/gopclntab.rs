//! Safe Go `.gopclntab` discovery, header parsing, and `runtime.moduledata`
//! resolution shared across `microscope-symbols` and `microscope-debuginfo`.
//!
//! Supports Go 1.18–1.19 (`0xffff_fff0`) and Go 1.20+ (`0xffff_fff1`) table
//! headers, named `.gopclntab` / `__gopclntab` / `.data.rel.ro.gopclntab`
//! sections, `.go.buildinfo` fallback scans for stripped binaries, and
//! `runtime.moduledata` scanning on both `x86_64` and `aarch64` ELF and Mach-O
//! binaries.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;

use object::{
    Object as _, ObjectSection as _, ObjectSymbol as _, ReadRef, RelocationFlags, SectionFlags,
    SectionKind, elf,
};

use super::parse::read_section_budgeted;
use super::{ParseBudget, SymbolError, macho};

/// Magic number for Go 1.2 through 1.15 `.gopclntab` headers.
pub const GO12_MAGIC: u32 = 0xffff_fffb;
/// Magic number for Go 1.16 and 1.17 `.gopclntab` headers.
pub const GO116_MAGIC: u32 = 0xffff_fffa;
/// Magic number for Go 1.18 and 1.19 `.gopclntab` headers.
pub const GO118_MAGIC: u32 = 0xffff_fff0;
/// Magic number for Go 1.20+ `.gopclntab` headers.
pub const GO120_MAGIC: u32 = 0xffff_fff1;

/// Minimum byte size of a 64-bit Go 1.18+/1.20+ `pcHeader`.
pub const GO_HEADER_SIZE: usize = 8 + 8 * 8;

/// Fixed prefix size of a Go 1.18+/1.20+ `_func` record.
pub const GO_FUNC_SIZE: usize = 44;

/// Canonical ELF and Mach-O section names carrying `.gopclntab`.
pub const GOPCLNTAB_SECTION_NAMES: [&str; 3] =
    [".gopclntab", "__gopclntab", ".data.rel.ro.gopclntab"];

const MODULE_PC_HEADER: u64 = 0;
const MODULE_FUNCNAMETAB: u64 = 1;
const MODULE_FTAB: u64 = 16;
const MODULE_FTAB_LENGTH: u64 = 17;
const MODULE_MINPC: u64 = 20;
const MODULE_TEXT: u64 = 22;
const MODULE_LATER_FIELDS: Range<u64> = 24..96;

/// Located `.gopclntab` payload and virtual address metadata.
#[derive(Debug, Clone)]
pub struct FoundPclntab<'data> {
    pub address: u64,
    pub data: Cow<'data, [u8]>,
    pub section_end: Option<u64>,
}

/// Recovered `runtime.moduledata` addresses for a Go binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GoModuleData {
    pub text: u64,
    pub gofunc: Option<u64>,
}

/// Decoded Go 1.18+/1.20+ `pcHeader` fields needed for symbol indexing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedPclntabHeader {
    pub magic: u32,
    pub ptr_size: usize,
    pub nfunc_u64: u64,
    pub nfunc: usize,
    pub header_text_start: u64,
    pub funcname_off_u64: u64,
    pub funcname_off: usize,
    pub pcln_off_u64: u64,
    pub pcln_off: usize,
}

/// Header-only check for whether an ELF or Mach-O object may contain a Go
/// `.gopclntab` / `__gopclntab` (either named directly or recoverable via buildinfo).
#[must_use]
pub fn may_have_gopclntab<'data, R: ReadRef<'data>>(object: &object::File<'data, R>) -> bool {
    GOPCLNTAB_SECTION_NAMES
        .iter()
        .any(|name| object.section_by_name(name).is_some())
        || object.section_by_name(".go.buildinfo").is_some()
        || object.section_by_name("__go_buildinfo").is_some()
}

/// Returns the first present named `.gopclntab` section name, if any.
#[must_use]
pub fn find_gopclntab_section_name<'data, R: ReadRef<'data>>(
    file: &object::File<'data, R>,
) -> Option<&'static str> {
    GOPCLNTAB_SECTION_NAMES
        .into_iter()
        .find(|name| file.section_by_name(name).is_some())
}

/// Returns `true` if `section` is executable under either ELF or Mach-O flags.
#[must_use]
pub fn is_executable_section(section: &object::Section<'_, '_>) -> bool {
    if section.kind() == SectionKind::Text {
        return true;
    }
    matches!(
        section.flags(),
        SectionFlags::Elf { sh_flags } if sh_flags & u64::from(elf::SHF_EXECINSTR) != 0
    ) || macho::is_macho_executable_section(section.flags())
}

/// Finds a `.gopclntab` payload in `object` by section name, falling back to an
/// 8-byte-aligned scan of non-executable allocated sections when `.go.buildinfo`
/// is present.
///
/// When `allow_go118` is `false`, the fallback header scan only matches Go
/// 1.20+ (`0xffff_fff1`).
pub fn find_gopclntab_raw<'data>(
    object: &object::File<'data>,
    allow_go118: bool,
    max_scan_bytes: Option<usize>,
) -> Result<Option<FoundPclntab<'data>>, object::Error> {
    for name in GOPCLNTAB_SECTION_NAMES {
        if let Some(section) = object.section_by_name(name) {
            let data = section.data()?;
            return Ok(Some(FoundPclntab {
                address: section.address(),
                data: Cow::Borrowed(data),
                section_end: section.address().checked_add(section.size()),
            }));
        }
    }

    Ok(scan_folded_gopclntab(object, allow_go118, max_scan_bytes))
}

/// Budgeted `.gopclntab` finder used by `microscope-symbols`, supporting
/// compressed sections and `.go.buildinfo` folded-table fallback scans.
pub fn find_gopclntab_budgeted<'data>(
    file: &object::File<'data>,
    decompressed_used: &mut u64,
    budget: &ParseBudget,
) -> Result<Option<FoundPclntab<'data>>, SymbolError> {
    if let Some(sec_name) = find_gopclntab_section_name(file) {
        let Some(sec) = file.section_by_name(sec_name) else {
            return Ok(None);
        };
        let address = sec.address();
        let section_end = address.checked_add(sec.size());
        let data = read_section_budgeted(file, sec_name, decompressed_used, budget)?;
        return Ok(Some(FoundPclntab {
            address,
            data,
            section_end,
        }));
    }

    Ok(scan_folded_gopclntab(
        file,
        true,
        Some(budget.max_input_bytes),
    ))
}

fn scan_folded_gopclntab<'data>(
    object: &object::File<'data>,
    allow_go118: bool,
    max_scan_bytes: Option<usize>,
) -> Option<FoundPclntab<'data>> {
    if object.section_by_name(".go.buildinfo").is_none()
        && object.section_by_name("__go_buildinfo").is_none()
    {
        return None;
    }

    let mut scanned = 0_usize;
    for section in object.sections() {
        let non_exec_alloc = match section.flags() {
            SectionFlags::Elf { sh_flags } => {
                let allocated = u64::from(elf::SHF_ALLOC);
                let executable = u64::from(elf::SHF_EXECINSTR);
                sh_flags & (allocated | executable) == allocated
            }
            SectionFlags::MachO { flags } => {
                !macho::is_code_section_flags(flags)
                    && !matches!(
                        section.kind(),
                        SectionKind::Text | SectionKind::Debug | SectionKind::Metadata
                    )
            }
            _ => false,
        };
        if !non_exec_alloc {
            continue;
        }

        let Ok(data) = section.data() else {
            continue;
        };
        if let Some(limit) = max_scan_bytes {
            scanned = scanned.saturating_add(data.len());
            if scanned > limit {
                break;
            }
        }

        let start = section.address();
        for offset in (aligned_offset(start)..data.len()).step_by(8) {
            if let Some(candidate) = data.get(offset..)
                && let Some(address) = start.checked_add(offset as u64)
                && plausible_header(candidate, allow_go118)
            {
                return Some(FoundPclntab {
                    address,
                    data: Cow::Borrowed(candidate),
                    section_end: None,
                });
            }
        }
    }

    None
}

/// Checks whether `data` starts with a plausible 64-bit Go 1.20+ (and
/// optionally Go 1.18/1.19) `pcHeader` whose table offsets are monotonic and
/// fit inside `data`.
#[must_use]
pub fn plausible_header(data: &[u8], allow_go118: bool) -> bool {
    let magic = read_u32_le(data, 0);
    let magic_ok = magic == Some(GO120_MAGIC) || (allow_go118 && magic == Some(GO118_MAGIC));
    if !magic_ok
        || data
            .get(4..8)
            .is_none_or(|bytes| !matches!(bytes, [0, 0, _, 8]))
    {
        return false;
    }

    let words = (3..8)
        .map(|index| read_u64_le(data, 8 + 8 * index))
        .collect::<Option<Vec<_>>>();
    words.is_some_and(|words| {
        matches!(words.as_slice(), [first, .., last]
            if *first >= GO_HEADER_SIZE as u64 && *last <= data.len() as u64)
            && words
                .windows(2)
                .all(|pair| matches!(pair, [before, after] if before <= after))
    })
}

/// Parses a Go 1.18–1.19 (`0xffff_fff0`) or Go 1.20+ (`0xffff_fff1`) `pcHeader`.
#[must_use]
pub fn parse_header(data: &[u8]) -> Option<ParsedPclntabHeader> {
    if data.len() < GO_HEADER_SIZE {
        return None;
    }
    let magic = read_u32_le(data, 0)?;
    if !matches!(magic, GO120_MAGIC | GO118_MAGIC) || data[4] != 0 || data[5] != 0 {
        return None;
    }
    let ptr_size = usize::from(data[7]);
    if ptr_size != 8 && ptr_size != 4 {
        return None;
    }
    let nfunc_u64 = read_word_le(data, 8, ptr_size)?;
    let header_text_start = read_word_le(data, 8 + 2 * ptr_size, ptr_size)?;
    let funcname_off_u64 = read_word_le(data, 8 + 3 * ptr_size, ptr_size)?;
    let pcln_off_u64 = read_word_le(data, 8 + 7 * ptr_size, ptr_size)?;
    let nfunc = usize::try_from(nfunc_u64).ok()?;
    let funcname_off = usize::try_from(funcname_off_u64).ok()?;
    let pcln_off = usize::try_from(pcln_off_u64).ok()?;
    Some(ParsedPclntabHeader {
        magic,
        ptr_size,
        nfunc_u64,
        nfunc,
        header_text_start,
        funcname_off_u64,
        funcname_off,
        pcln_off_u64,
        pcln_off,
    })
}

/// Scans writable ELF/Mach-O sections and `RELATIVE` dynamic relocations
/// (`x86_64` and `aarch64`) for Go's `runtime.moduledata` to recover
/// `textStart` and (when `section_end` is known) `gofunc`.
#[must_use]
pub fn find_moduledata(
    file: &object::File<'_>,
    table_addr: u64,
    section_end: Option<u64>,
    data: &[u8],
    ptr_size: usize,
) -> Option<GoModuleData> {
    if ptr_size != 8 || table_addr == 0 {
        return None;
    }
    let nfunc = read_u64_le(data, 8)?;
    let funcname_off = read_u64_le(data, 8 + 3 * 8)?;
    let pcln_off = read_u64_le(data, 8 + 7 * 8)?;
    let first_entry = u64::from(read_u32_le(data, usize::try_from(pcln_off).ok()?)?);

    let funcnametab = table_addr.checked_add(funcname_off)?;
    let ftab = table_addr.checked_add(pcln_off)?;
    let expected_ftab_len = nfunc.checked_add(1)?;

    let writable = u64::from(elf::SHF_ALLOC | elf::SHF_WRITE);
    let sections: Vec<(u64, &[u8])> = file
        .sections()
        .filter(|sec| match sec.flags() {
            SectionFlags::Elf { sh_flags } => sh_flags & writable == writable,
            SectionFlags::MachO { .. } => macho::is_section_writable(file, sec),
            _ => false,
        })
        .filter_map(|sec| Some((sec.address(), sec.data().ok()?)))
        .collect();
    let relative: BTreeMap<u64, u64> = file
        .dynamic_relocations()
        .into_iter()
        .flatten()
        .filter(|(_, rel)| {
            matches!(
                rel.flags(),
                RelocationFlags::Elf { r_type }
                    if r_type == elf::R_X86_64_RELATIVE || r_type == elf::R_AARCH64_RELATIVE
            )
        })
        .filter_map(|(addr, rel)| Some((addr, u64::try_from(rel.addend()).ok()?)))
        .collect();

    let read_word = |addr: u64| -> Option<u64> {
        if let Some(&val) = relative.get(&addr) {
            return Some(val);
        }
        let (start, sec_data) = sections
            .iter()
            .find(|(s, d)| *s <= addr && addr - *s < d.len() as u64)?;
        let off = usize::try_from(addr - *start).ok()?;
        read_u64_le(sec_data, off)
    };

    let mut candidates: Vec<u64> = relative
        .iter()
        .filter(|(_, val)| **val == table_addr)
        .map(|(addr, _)| *addr)
        .collect();
    for (start, sec_data) in &sections {
        candidates.extend(
            (aligned_offset(*start)..sec_data.len().saturating_sub(7))
                .step_by(8)
                .filter(|&off| read_u64_le(sec_data, off) == Some(table_addr))
                .filter_map(|off| start.checked_add(off as u64)),
        );
    }
    candidates.sort_unstable();
    candidates.dedup();

    candidates.into_iter().find_map(|module| {
        let field = |idx: u64| read_word(module.checked_add(idx.checked_mul(8)?)?);
        let text = field(MODULE_TEXT)?;
        let valid = field(MODULE_PC_HEADER) == Some(table_addr)
            && field(MODULE_FUNCNAMETAB) == Some(funcnametab)
            && field(MODULE_FTAB) == Some(ftab)
            && field(MODULE_FTAB_LENGTH) == Some(expected_ftab_len)
            && field(MODULE_MINPC) == text.checked_add(first_entry);
        valid.then(|| GoModuleData {
            text,
            gofunc: section_end.and_then(|end| {
                MODULE_LATER_FIELDS
                    .filter(|&index| field(index) == Some(end))
                    .find_map(|index| field(index - 1))
                    .filter(|gofunc| (table_addr..end).contains(gofunc))
            }),
        })
    })
}

/// Finds the address of `runtime.text` (or `_runtime.text` on Mach-O) in `file`.
#[must_use]
pub fn find_runtime_text_symbol(file: &object::File<'_>) -> Option<u64> {
    let is_macho = macho::is_macho(file);
    file.symbols()
        .find(|sym| {
            sym.name_bytes().is_ok_and(|raw| {
                raw == b"runtime.text"
                    || (is_macho && macho::strip_leading_underscore(raw) == b"runtime.text")
            })
        })
        .map(|sym| sym.address())
}

/// Resolves the executable `textStart` base address for a parsed `.gopclntab`.
///
/// Checks `.microscope.go_text`, `runtime.moduledata`, `runtime.text`, the
/// `pcHeader.textStart` field, and `.text` / `__text`.
#[must_use]
pub fn resolve_text_start(
    file: &object::File<'_>,
    found: &FoundPclntab<'_>,
    header: &ParsedPclntabHeader,
    exec_ranges: &[(u64, u64)],
) -> Option<u64> {
    if header.nfunc == 0 || header.pcln_off >= found.data.len() || exec_ranges.is_empty() {
        return None;
    }
    let ft_bytes = header.nfunc.checked_add(1)?.checked_mul(8)?;
    let ftab = found
        .data
        .get(header.pcln_off..header.pcln_off.checked_add(ft_bytes)?)?;
    let first_entry = u64::from(read_u32_le(ftab, 0)?);
    let last_end = u64::from(read_u32_le(ftab, header.nfunc * 8)?);

    let fits_exec = |base: u64| -> bool {
        let Some(min_pc) = base.checked_add(first_entry) else {
            return false;
        };
        let Some(max_pc) = base.checked_add(last_end) else {
            return false;
        };
        max_pc > min_pc && exec_ranges.iter().any(|&(s, e)| s <= min_pc && max_pc <= e)
    };

    let embedded_text = file
        .section_by_name(super::extract::GO_TEXT_SECTION_NAME)
        .and_then(|s| s.data().ok())
        .filter(|d| d.len() == 8)
        .and_then(|d| d.try_into().ok().map(u64::from_le_bytes));

    embedded_text
        .filter(|&b| fits_exec(b))
        .or_else(|| {
            find_moduledata(
                file,
                found.address,
                found.section_end,
                &found.data,
                header.ptr_size,
            )
            .map(|m| m.text)
            .filter(|&b| fits_exec(b))
        })
        .or_else(|| find_runtime_text_symbol(file).filter(|&b| fits_exec(b)))
        .or_else(|| {
            (header.header_text_start != 0 && fits_exec(header.header_text_start))
                .then_some(header.header_text_start)
        })
        .or_else(|| {
            file.section_by_name(".text")
                .or_else(|| file.section_by_name("__text"))
                .filter(is_executable_section)
                .map(|s| s.address())
                .filter(|&b| fits_exec(b))
        })
}

const fn aligned_offset(start: u64) -> usize {
    ((8 - start % 8) % 8) as usize
}

pub(crate) fn read_u32_le(data: &[u8], offset: usize) -> Option<u32> {
    let b = data.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_u64_le(data: &[u8], offset: usize) -> Option<u64> {
    let b = data.get(offset..offset.checked_add(8)?)?;
    Some(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

fn read_word_le(data: &[u8], offset: usize, ptr_size: usize) -> Option<u64> {
    if ptr_size == 8 {
        read_u64_le(data, offset)
    } else {
        read_u32_le(data, offset).map(u64::from)
    }
}
