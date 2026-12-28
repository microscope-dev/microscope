use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Read as _;
use std::time::Instant;

use object::{
    Architecture, CompressedData, CompressionFormat, Object as _, ObjectSection as _,
    ObjectSymbol as _, RelocationFlags, SectionFlags, SectionKind, SymbolKind, SymbolSection, elf,
};

use super::dwarf::collect_dwarf;
use super::index::{IndexBuilder, InlineFrame, LineSpan, NO_INDEX, SymbolSpan, SymtabSpan};
use super::{ParseBudget, SymbolError, SymbolIndex, SymbolMetadata, demangle_symbol_cow, macho};

const SMALL_DECOMPRESS_CLAIM: u64 = 1024 * 1024;
const GO120_MAGIC: u32 = 0xffff_fff1;
const GO_HEADER_SIZE: usize = 8 + 8 * 8;
const GO_FUNC_SIZE: usize = 44;

#[derive(Debug, Clone, Copy)]
pub struct RawRange {
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) depth: u32,
    pub(super) order: u32,
    pub(super) chain: ChainId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChainId(pub(super) u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChainNode {
    pub(super) frame: InlineFrame,
    pub(super) parent: Option<ChainId>,
}

#[derive(Default)]
pub struct DwarfRanges {
    pub(super) ranges: Vec<RawRange>,
    pub(super) chains: InlineChains,
}

/// Interned parent-pointer trie of inline chains shared across DWARF address ranges.
///
/// Avoids cloning a `Vec<InlineFrame>` for every range during DIE traversal;
/// chains are materialized into the flat `inlines` table only for winning spans.
#[derive(Default)]
pub struct InlineChains {
    pub(super) nodes: Vec<ChainNode>,
    ids: foldhash::HashMap<ChainNode, ChainId>,
}

impl InlineChains {
    pub(super) fn intern(
        &mut self,
        frame: InlineFrame,
        parent: Option<ChainId>,
    ) -> Result<ChainId, SymbolError> {
        let node = ChainNode { frame, parent };
        if let Some(&id) = self.ids.get(&node) {
            return Ok(id);
        }
        let id = ChainId(
            u32::try_from(self.nodes.len())
                .map_err(|_| SymbolError::BudgetExceeded("inline chain overflow".to_owned()))?,
        );
        if let Some(p) = parent
            && p.0 >= id.0
        {
            return Err(SymbolError::MalformedIndex(
                "invalid inline parent chain id".to_owned(),
            ));
        }
        self.nodes.push(node);
        self.ids.insert(node, id);
        Ok(id)
    }

    fn frames(&self, id: ChainId) -> Result<Vec<InlineFrame>, SymbolError> {
        let mut out = Vec::new();
        let mut current = Some(id);
        let mut prev_id = u32::MAX;
        while let Some(cid) = current {
            if cid.0 >= prev_id {
                return Err(SymbolError::MalformedIndex(
                    "cyclic inline chain".to_owned(),
                ));
            }
            let node = self.nodes.get(cid.0 as usize).ok_or_else(|| {
                SymbolError::MalformedIndex("inline chain id out of bounds".to_owned())
            })?;
            out.push(node.frame);
            prev_id = cid.0;
            current = node.parent;
        }
        Ok(out)
    }
}

pub fn parse_elf(
    bytes: &[u8],
    budget: &ParseBudget,
) -> Result<(SymbolIndex, SymbolMetadata), SymbolError> {
    if bytes.len() > budget.max_input_bytes {
        return Err(SymbolError::BudgetExceeded(
            "ELF file exceeds max input bytes".to_owned(),
        ));
    }

    let file = object::File::parse(bytes).map_err(|e| SymbolError::NotElf(e.to_string()))?;
    if !matches!(file, object::File::Elf32(_) | object::File::Elf64(_)) {
        return Err(SymbolError::NotElf("expected ELF32 or ELF64".to_owned()));
    }
    parse_parsed_object(&file, budget)
}

/// Parses either an ELF (`ELF32`/`ELF64`) or Mach-O (`MH_EXECUTE`, `MH_DYLIB`,
/// `MH_DSYM`, or universal fat32/fat64) object under `budget`.
pub fn parse_object(
    bytes: &[u8],
    budget: &ParseBudget,
) -> Result<(SymbolIndex, SymbolMetadata), SymbolError> {
    if bytes.len() > budget.max_input_bytes {
        return Err(SymbolError::BudgetExceeded(
            "object file exceeds max input bytes".to_owned(),
        ));
    }

    let slice = macho::extract_object_slice(bytes)?;
    let file = object::File::parse(slice).map_err(|e| SymbolError::NotElf(e.to_string()))?;
    if !macho::is_supported_object(&file) {
        return Err(SymbolError::NotElf(
            "expected ELF32, ELF64, Mach-O32, or Mach-O64".to_owned(),
        ));
    }
    parse_parsed_object(&file, budget)
}

fn parse_parsed_object(
    file: &object::File<'_>,
    budget: &ParseBudget,
) -> Result<(SymbolIndex, SymbolMetadata), SymbolError> {
    let build_id = macho::extract_build_id_from_file(file)?;
    let arch = arch_name(file.architecture()).to_owned();

    let started = Instant::now();
    let mut builder = IndexBuilder::new(*budget);
    let mut decompressed_used = 0_u64;

    let mut raw_symtab: Vec<(u64, u64, u32)> = Vec::new();
    let has_symtab = collect_object_symbols(file, &mut builder, &mut raw_symtab, budget)?;

    let mut line_spans = Vec::new();
    let mut dwarf_ranges = DwarfRanges::default();
    let has_dwarf = collect_dwarf(
        file,
        &mut builder,
        &mut dwarf_ranges,
        &mut line_spans,
        &mut decompressed_used,
        started,
        budget,
    )?;

    let has_gopclntab = collect_gopclntab(
        file,
        &mut builder,
        &mut raw_symtab,
        &mut decompressed_used,
        budget,
    )?;

    let (inlines, spans) = flatten_dwarf_spans(&dwarf_ranges, budget)?;
    let line_spans = normalize_line_spans(line_spans, budget);
    let symtab_spans = normalize_symtab_spans(raw_symtab, budget);

    let index = builder.finish(
        build_id.clone(),
        arch.clone(),
        has_dwarf,
        has_symtab,
        has_gopclntab,
        inlines,
        spans,
        line_spans,
        symtab_spans,
    );

    let symbol_count = u32::try_from(index.functions().len()).unwrap_or(u32::MAX);
    let range_count = u32::try_from(
        index
            .spans()
            .len()
            .saturating_add(index.symtab_spans().len()),
    )
    .unwrap_or(u32::MAX);

    let meta = SymbolMetadata {
        build_id,
        arch,
        has_dwarf,
        has_symtab,
        has_gopclntab,
        symbol_count,
        range_count,
    };

    Ok((index, meta))
}

const fn arch_name(arch: Architecture) -> &'static str {
    match arch {
        Architecture::X86_64 => "x86_64",
        Architecture::Aarch64 => "aarch64",
        Architecture::I386 => "i386",
        Architecture::Arm => "arm",
        Architecture::Riscv64 => "riscv64",
        _ => "unknown",
    }
}

fn is_executable_section(section: &object::Section<'_, '_>) -> bool {
    if section.kind() == SectionKind::Text {
        return true;
    }
    matches!(
        section.flags(),
        SectionFlags::Elf { sh_flags } if sh_flags & u64::from(elf::SHF_EXECINSTR) != 0
    ) || macho::is_macho_executable_section(section.flags())
}

fn collect_object_symbols(
    file: &object::File<'_>,
    builder: &mut IndexBuilder,
    out: &mut Vec<(u64, u64, u32)>,
    budget: &ParseBudget,
) -> Result<bool, SymbolError> {
    let is_macho = macho::is_macho(file);
    let mut section_bounds: BTreeMap<usize, (u64, u64)> = BTreeMap::new();
    for section in file.sections() {
        if is_executable_section(&section) {
            let start = section.address();
            let end = start.saturating_add(section.size());
            if end > start {
                section_bounds.insert(section.index().0, (start, end));
            }
        }
    }

    let mut had_static = false;
    let mut raw_entries: Vec<(u64, u64, u64, u8, String)> = Vec::new();
    let mut raw_name_bytes = 0_usize;
    for (priority, sym) in file
        .symbols()
        .map(|s| (0_u8, s))
        .chain(file.dynamic_symbols().map(|s| (1_u8, s)))
    {
        if !matches!(sym.kind(), SymbolKind::Text | SymbolKind::Unknown) {
            continue;
        }
        let SymbolSection::Section(sec_idx) = sym.section() else {
            continue;
        };
        let Some(&(_, sec_end)) = section_bounds.get(&sec_idx.0) else {
            continue;
        };
        let addr = sym.address();
        if addr == 0 || addr >= sec_end {
            continue;
        }
        let Ok(name) = sym.name() else {
            continue;
        };
        if name.is_empty() || name.starts_with("$x") || name.starts_with("$d") {
            continue;
        }
        if priority == 0 {
            had_static = true;
        }
        let size = sym.size();
        let clean = if is_macho {
            macho::strip_macho_leading_underscore(name)
        } else {
            name
        };
        let demangled = demangle_symbol_cow(clean);
        let name_str: &str = if demangled.len() > 65_536 {
            let mut end = 65_536;
            while !demangled.is_char_boundary(end) {
                end -= 1;
            }
            &demangled[..end]
        } else {
            &demangled
        };
        raw_name_bytes = raw_name_bytes
            .saturating_add(name_str.len())
            .saturating_add(size_of::<String>());
        if raw_name_bytes > budget.max_string_bytes.saturating_mul(2) {
            break;
        }
        raw_entries.push((addr, size, sec_end, priority, name_str.to_owned()));
        if raw_entries.len() >= budget.max_spans {
            break;
        }
    }

    raw_entries.sort_by(|a, b| a.0.cmp(&b.0).then(a.3.cmp(&b.3)).then(b.1.cmp(&a.1)));

    for i in 0..raw_entries.len() {
        let (addr, size, sec_end, _, ref name) = raw_entries[i];
        let next_addr = raw_entries
            .get(i + 1..)
            .and_then(|tail| tail.iter().map(|e| e.0).find(|&next| next > addr))
            .filter(|&next| next <= sec_end);
        let end = if size > 0 {
            addr.saturating_add(size)
        } else if let Some(next) = next_addr {
            next
        } else if is_macho {
            sec_end
        } else {
            addr.saturating_add(1)
        };
        if end <= addr {
            continue;
        }
        let func_id = builder.intern_function(name, NO_INDEX, 0)?;
        out.push((addr, end, func_id));
    }

    Ok(had_static)
}

pub fn read_section_budgeted<'data>(
    file: &object::File<'data>,
    name: &str,
    used: &mut u64,
    budget: &ParseBudget,
) -> Result<Cow<'data, [u8]>, SymbolError> {
    let Some(section) = macho::find_section(file, name) else {
        return Ok(Cow::Borrowed(&[]));
    };
    let data = section
        .compressed_data()
        .map_err(|e| SymbolError::Decompress(format!("{name}: {e}")))?;
    decompress_section(name, data, used, budget)
}

fn decompress_section<'data>(
    name: &str,
    data: CompressedData<'data>,
    used: &mut u64,
    budget: &ParseBudget,
) -> Result<Cow<'data, [u8]>, SymbolError> {
    if data.format == CompressionFormat::None {
        return Ok(Cow::Borrowed(data.data));
    }
    let claimed = data.uncompressed_size;
    let compressed_len = data.data.len() as u64;
    if claimed > SMALL_DECOMPRESS_CLAIM
        && claimed > compressed_len.saturating_mul(budget.max_decompression_ratio)
    {
        return Err(SymbolError::BudgetExceeded(format!(
            "{name} decompression ratio exceeded"
        )));
    }
    let next_used = used.saturating_add(claimed);
    if next_used > budget.max_decompressed_bytes {
        return Err(SymbolError::BudgetExceeded(format!(
            "{name} decompressed size exceeded budget"
        )));
    }
    let size = usize::try_from(claimed)
        .map_err(|_| SymbolError::BudgetExceeded(format!("{name} size overflow")))?;
    if data.format == CompressionFormat::Zstandard {
        let out = zstd::bulk::decompress(data.data, size)
            .map_err(|e| SymbolError::Decompress(format!("{name} zstd: {e}")))?;
        if out.len() != size {
            return Err(SymbolError::Decompress(format!(
                "{name} zstd stream length mismatch"
            )));
        }
        *used = next_used;
        return Ok(Cow::Owned(out));
    }
    let (codec, decoder): (&str, Box<dyn std::io::Read + '_>) = match data.format {
        CompressionFormat::Zlib => ("zlib", Box::new(flate2::read::ZlibDecoder::new(data.data))),
        _ => {
            return Err(SymbolError::Decompress(format!(
                "{name} unsupported compression format"
            )));
        }
    };

    let mut out = Vec::new();
    out.try_reserve_exact(size)
        .map_err(|_| SymbolError::BudgetExceeded(format!("{name} allocation")))?;
    decoder
        .take(claimed.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|e| SymbolError::Decompress(format!("{name} {codec}: {e}")))?;
    if out.len() != size {
        return Err(SymbolError::Decompress(format!(
            "{name} {codec} stream length mismatch"
        )));
    }

    *used = next_used;
    Ok(Cow::Owned(out))
}

/// Scans writable sections and `RELATIVE` relocations for Go's `runtime.moduledata` to recover `textStart`.
///
/// PIE and cgo Go binaries often leave `textStart == 0` in the `.gopclntab`
/// header, so we locate `moduledata` by its pointer to the `pcHeader` and
/// cross-check neighboring fields (`funcnametab`, `ftab`, `minpc`).
fn find_go_moduledata_text(
    file: &object::File<'_>,
    table_addr: u64,
    nfunc: u64,
    funcname_off: u64,
    pcln_off: u64,
    first_entry: u64,
    ptr_size: usize,
) -> Option<u64> {
    const MODULE_PC_HEADER: u64 = 0;
    const MODULE_FUNCNAMETAB: u64 = 1;
    const MODULE_FTAB: u64 = 16;
    const MODULE_FTAB_LENGTH: u64 = 17;
    const MODULE_MINPC: u64 = 20;
    const MODULE_TEXT: u64 = 22;

    if ptr_size != 8 || table_addr == 0 {
        return None;
    }

    let funcnametab = table_addr.checked_add(funcname_off)?;
    let ftab = table_addr.checked_add(pcln_off)?;
    let expected_ftab_len = nfunc.checked_add(1)?;

    let writable = u64::from(elf::SHF_ALLOC | elf::SHF_WRITE);
    let sections: Vec<(u64, &[u8])> = file
        .sections()
        .filter(|sec| {
            matches!(
                sec.flags(),
                SectionFlags::Elf { sh_flags } if sh_flags & writable == writable
            ) || macho::is_macho_writable_section(sec)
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
        let (start, data) = sections
            .iter()
            .find(|(s, d)| *s <= addr && addr - *s < d.len() as u64)?;
        let off = usize::try_from(addr - *start).ok()?;
        read_word_le(data, off, 8)
    };

    let mut candidates: Vec<u64> = relative
        .iter()
        .filter(|(_, val)| **val == table_addr)
        .map(|(addr, _)| *addr)
        .collect();
    for (start, data) in &sections {
        let align_off = usize::try_from((8 - (*start % 8)) % 8).unwrap_or(0);
        let mut off = align_off;
        while off.saturating_add(8) <= data.len() {
            if read_word_le(data, off, 8) == Some(table_addr)
                && let Some(addr) = start.checked_add(off as u64)
            {
                candidates.push(addr);
            }
            off += 8;
        }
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
        valid.then_some(text)
    })
}

pub fn resolve_gopclntab_text_start(file: &object::File<'_>) -> Option<u64> {
    resolve_gopclntab_text_start_with_budget(file, &ParseBudget::SERVER)
}

pub fn resolve_gopclntab_text_start_with_budget(
    file: &object::File<'_>,
    budget: &ParseBudget,
) -> Option<u64> {
    let sec_name = if file.section_by_name(".gopclntab").is_some() {
        ".gopclntab"
    } else if file.section_by_name(".data.rel.ro.gopclntab").is_some() {
        ".data.rel.ro.gopclntab"
    } else if file.section_by_name("__gopclntab").is_some() {
        "__gopclntab"
    } else {
        return None;
    };
    let sec = file.section_by_name(sec_name)?;
    let table_addr = sec.address();
    let mut used = 0_u64;
    let data = read_section_budgeted(file, sec_name, &mut used, budget).ok()?;
    if data.len() < GO_HEADER_SIZE {
        return None;
    }
    let magic = read_u32_le(&data, 0)?;
    if magic != GO120_MAGIC || data[4] != 0 || data[5] != 0 {
        return None;
    }
    let ptr_size = usize::from(data[7]);
    if ptr_size != 8 && ptr_size != 4 {
        return None;
    }
    let nfunc_u64 = read_word_le(&data, 8, ptr_size)?;
    let header_text_start = read_word_le(&data, 8 + 2 * ptr_size, ptr_size)?;
    let funcname_off_u64 = read_word_le(&data, 8 + 3 * ptr_size, ptr_size)?;
    let pcln_off_u64 = read_word_le(&data, 8 + 7 * ptr_size, ptr_size)?;
    let nfunc = usize::try_from(nfunc_u64).ok()?;
    let pcln_off = usize::try_from(pcln_off_u64).ok()?;
    if nfunc == 0 || pcln_off >= data.len() {
        return None;
    }
    let ft_bytes = nfunc.checked_add(1)?.checked_mul(8)?;
    let ftab = data.get(pcln_off..pcln_off.checked_add(ft_bytes)?)?;
    let first_entry = u64::from(read_u32_le(ftab, 0)?);
    let last_end = u64::from(read_u32_le(ftab, nfunc * 8)?);

    let exec_ranges: Vec<(u64, u64)> = file
        .sections()
        .filter(is_executable_section)
        .filter_map(|s| {
            let start = s.address();
            let end = start.checked_add(s.size())?;
            (end > start).then_some((start, end))
        })
        .collect();
    if exec_ranges.is_empty() {
        return None;
    }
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
            find_go_moduledata_text(
                file,
                table_addr,
                nfunc_u64,
                funcname_off_u64,
                pcln_off_u64,
                first_entry,
                ptr_size,
            )
            .filter(|&b| fits_exec(b))
        })
        .or_else(|| {
            file.symbols()
                .find(|sym| {
                    matches!(
                        sym.name_bytes().ok(),
                        Some(b"runtime.text" | b"_runtime.text")
                    )
                })
                .map(|sym| sym.address())
                .filter(|&b| fits_exec(b))
        })
        .or_else(|| {
            (header_text_start != 0 && fits_exec(header_text_start)).then_some(header_text_start)
        })
        .or_else(|| {
            file.section_by_name(".text")
                .or_else(|| file.section_by_name("__text"))
                .filter(is_executable_section)
                .map(|s| s.address())
                .filter(|&b| fits_exec(b))
        })
}

#[expect(
    clippy::too_many_lines,
    reason = "parses Go 1.16/1.18/1.20+ pclntab header, resolves textStart via embedded/moduledata/symtab/.text, and indexes function ranges"
)]
fn collect_gopclntab(
    file: &object::File<'_>,
    builder: &mut IndexBuilder,
    out: &mut Vec<(u64, u64, u32)>,
    decompressed_used: &mut u64,
    budget: &ParseBudget,
) -> Result<bool, SymbolError> {
    let sec_name = if file.section_by_name(".gopclntab").is_some() {
        ".gopclntab"
    } else if file.section_by_name(".data.rel.ro.gopclntab").is_some() {
        ".data.rel.ro.gopclntab"
    } else if file.section_by_name("__gopclntab").is_some() {
        "__gopclntab"
    } else {
        return Ok(false);
    };
    let table_addr = file
        .section_by_name(sec_name)
        .map_or(0, |sec| sec.address());
    let data = read_section_budgeted(file, sec_name, decompressed_used, budget)?;
    if data.len() < GO_HEADER_SIZE {
        return Ok(false);
    }
    let magic = read_u32_le(&data, 0).unwrap_or(0);
    if magic != GO120_MAGIC || data[4] != 0 || data[5] != 0 {
        return Ok(false);
    }
    let ptr_size = usize::from(data[7]);
    if ptr_size != 8 && ptr_size != 4 {
        return Ok(false);
    }
    let nfunc_u64 = read_word_le(&data, 8, ptr_size).unwrap_or(0);
    let header_text_start = read_word_le(&data, 8 + 2 * ptr_size, ptr_size).unwrap_or(0);
    let funcname_off_u64 = read_word_le(&data, 8 + 3 * ptr_size, ptr_size).unwrap_or(0);
    let pcln_off_u64 = read_word_le(&data, 8 + 7 * ptr_size, ptr_size).unwrap_or(0);

    let (Ok(nfunc), Ok(funcname_off), Ok(pcln_off)) = (
        usize::try_from(nfunc_u64),
        usize::try_from(funcname_off_u64),
        usize::try_from(pcln_off_u64),
    ) else {
        return Ok(false);
    };
    if nfunc == 0 || nfunc > budget.max_functions || pcln_off >= data.len() {
        return Ok(false);
    }
    let funcnametab = data.get(funcname_off..).unwrap_or(&[]);
    let ft_entries = nfunc.saturating_add(1);
    let Some(ft_bytes) = ft_entries.checked_mul(8) else {
        return Ok(false);
    };
    let Some(ftab) = data.get(pcln_off..pcln_off.saturating_add(ft_bytes)) else {
        return Ok(false);
    };

    let exec_ranges: Vec<(u64, u64)> = file
        .sections()
        .filter(is_executable_section)
        .filter_map(|sec| {
            let start = sec.address();
            let end = start.checked_add(sec.size())?;
            (end > start).then_some((start, end))
        })
        .collect();
    if exec_ranges.is_empty() {
        return Ok(false);
    }

    let first_entry = u64::from(read_u32_le(ftab, 0).unwrap_or(0));
    let last_end = u64::from(read_u32_le(ftab, nfunc * 8).unwrap_or(0));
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
        .and_then(|sec| sec.data().ok())
        .filter(|d| d.len() == 8)
        .and_then(|d| d.try_into().ok().map(u64::from_le_bytes));

    let Some(text_start) = embedded_text
        .filter(|&b| fits_exec(b))
        .or_else(|| {
            find_go_moduledata_text(
                file,
                table_addr,
                nfunc_u64,
                funcname_off_u64,
                pcln_off_u64,
                first_entry,
                ptr_size,
            )
            .filter(|&b| fits_exec(b))
        })
        .or_else(|| {
            file.symbols()
                .find(|sym| {
                    matches!(
                        sym.name_bytes().ok(),
                        Some(b"runtime.text" | b"_runtime.text")
                    )
                })
                .map(|sym| sym.address())
                .filter(|&b| fits_exec(b))
        })
        .or_else(|| {
            (header_text_start != 0 && fits_exec(header_text_start)).then_some(header_text_start)
        })
        .or_else(|| {
            file.section_by_name(".text")
                .or_else(|| file.section_by_name("__text"))
                .filter(is_executable_section)
                .map(|sec| sec.address())
                .filter(|&b| fits_exec(b))
        })
    else {
        return Ok(false);
    };

    let mut added = false;
    for i in 0..nfunc {
        let off = i * 8;
        let entry_off = u64::from(read_u32_le(ftab, off).unwrap_or(0));
        let next_off = u64::from(read_u32_le(ftab, off + 8).unwrap_or(0));
        let func_info_off = read_u32_le(ftab, off + 4).unwrap_or(0) as usize;
        if next_off <= entry_off {
            continue;
        }
        let info_pos = pcln_off.saturating_add(func_info_off);
        if info_pos.saturating_add(GO_FUNC_SIZE) > data.len() {
            continue;
        }
        let name_off = read_u32_le(&data, info_pos + 4).unwrap_or(u32::MAX) as usize;
        let Some(name_slice) = funcnametab.get(name_off..) else {
            continue;
        };
        let end_nul = name_slice
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(name_slice.len())
            .min(1024);
        let Ok(name) = std::str::from_utf8(&name_slice[..end_nul]) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let start = text_start.saturating_add(entry_off);
        let end = text_start.saturating_add(next_off);
        if end > start && exec_ranges.iter().any(|&(s, e)| s <= start && end <= e) {
            let func_id = builder.intern_function(name, NO_INDEX, 0)?;
            out.push((start, end, func_id));
            added = true;
        }
    }

    Ok(added)
}

fn read_u32_le(data: &[u8], offset: usize) -> Option<u32> {
    let b = data.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn read_word_le(data: &[u8], offset: usize, ptr_size: usize) -> Option<u64> {
    if ptr_size == 8 {
        let b = data.get(offset..offset.checked_add(8)?)?;
        Some(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    } else {
        read_u32_le(data, offset).map(u64::from)
    }
}

/// Flattens overlapping DWARF subprogram and inline ranges into disjoint, sorted `SymbolSpan`s.
///
/// Uses a sweep line over range endpoints; at each interval the deepest active
/// inline chain wins (ties broken by traversal `order`), and adjacent intervals
/// sharing a chain are merged.
fn flatten_dwarf_spans(
    dwarf: &DwarfRanges,
    budget: &ParseBudget,
) -> Result<(Vec<InlineFrame>, Vec<SymbolSpan>), SymbolError> {
    let ranges = &dwarf.ranges;
    if ranges.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    // Pack `(is_start, idx)` into one `u64` (end=0 < start=1) so events stay 16 bytes
    // and sort cleanly by `(addr, is_start, idx)`.
    let mut events: Vec<(u64, u64)> = Vec::with_capacity(ranges.len() * 2);
    for (idx, r) in ranges.iter().enumerate() {
        if r.end > r.start {
            let idx_u64 = idx as u64;
            events.push((r.start, (1_u64 << 63) | idx_u64));
            events.push((r.end, idx_u64));
        }
    }
    events.sort_unstable();

    // Active nesting depth is tiny (typically 1..10 inline frames), so a sorted Vec
    // stays entirely in L1 cache and beats a BTreeSet by avoiding pointer chasing.
    let mut active: Vec<(u32, u32, usize)> = Vec::with_capacity(16);
    let mut inlines: Vec<InlineFrame> = Vec::new();
    let mut materialized: foldhash::HashMap<ChainId, (u32, u32)> = foldhash::HashMap::default();
    let mut spans: Vec<SymbolSpan> = Vec::with_capacity(ranges.len());

    let Some(&(mut prev_addr, _)) = events.first() else {
        return Ok((Vec::new(), Vec::new()));
    };
    let mut i = 0_usize;

    while let Some(&(addr, _)) = events.get(i) {
        if addr > prev_addr
            && let Some(&(_, _, winner_idx)) = active.last()
        {
            let winner = ranges.get(winner_idx).ok_or_else(|| {
                SymbolError::MalformedIndex("winner range index out of bounds".to_owned())
            })?;
            let chain = winner.chain;
            let (inline_start, inline_count) = if let Some(&cached) = materialized.get(&chain) {
                cached
            } else {
                let start = inlines.len();
                let frames = dwarf.chains.frames(chain)?;
                inlines.extend(frames);
                let count = u32::try_from(inlines.len() - start).map_err(|_| {
                    SymbolError::BudgetExceeded("inline frame count overflow".to_owned())
                })?;
                if count != winner.depth {
                    return Err(SymbolError::MalformedIndex(
                        "inline chain depth mismatch".to_owned(),
                    ));
                }
                let span = (
                    u32::try_from(start).map_err(|_| {
                        SymbolError::BudgetExceeded("inline table overflow".to_owned())
                    })?,
                    count,
                );
                materialized.insert(chain, span);
                span
            };

            if let Some(last) = spans.last_mut()
                && last.end == prev_addr
                && last.inline_start == inline_start
                && last.inline_count == inline_count
            {
                last.end = addr;
            } else if spans.len() < budget.max_spans {
                spans.push(SymbolSpan {
                    start: prev_addr,
                    end: addr,
                    inline_start,
                    inline_count,
                });
            }
        }

        while let Some(&(ev_addr, packed)) = events.get(i) {
            if ev_addr != addr {
                break;
            }
            let is_start = (packed >> 63) != 0;
            let idx = usize::try_from(packed & ((1_u64 << 63) - 1)).map_err(|_| {
                SymbolError::MalformedIndex("range event index out of bounds".to_owned())
            })?;
            let range = ranges.get(idx).ok_or_else(|| {
                SymbolError::MalformedIndex("range index out of bounds".to_owned())
            })?;
            let entry = (range.depth, range.order, idx);
            if is_start {
                if let Err(pos) = active.binary_search(&entry) {
                    active.insert(pos, entry);
                }
            } else if let Ok(pos) = active.binary_search(&entry) {
                active.remove(pos);
            }
            i += 1;
        }
        prev_addr = addr;
    }

    Ok((inlines, spans))
}

fn normalize_line_spans(mut spans: Vec<LineSpan>, budget: &ParseBudget) -> Vec<LineSpan> {
    spans.retain(|s| s.end > s.start && s.file != NO_INDEX && s.line > 0);
    spans.sort_unstable_by(|a, b| a.start.cmp(&b.start).then(b.end.cmp(&a.end)));
    let mut out: Vec<LineSpan> = Vec::with_capacity(spans.len().min(budget.max_line_spans));
    for mut s in spans {
        if out.len() >= budget.max_line_spans {
            break;
        }
        if let Some(last) = out.last_mut() {
            if s.start < last.end {
                if s.end <= last.end {
                    continue;
                }
                s.start = last.end;
            }
            let same_location =
                last.file == s.file && last.line == s.line && last.column == s.column;
            if last.end == s.start && same_location {
                last.end = s.end;
                continue;
            }
        }
        out.push(s);
    }
    out
}

fn normalize_symtab_spans(mut raw: Vec<(u64, u64, u32)>, budget: &ParseBudget) -> Vec<SymtabSpan> {
    raw.retain(|&(start, end, _)| end > start);
    raw.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut out: Vec<SymtabSpan> = Vec::with_capacity(raw.len().min(budget.max_spans));
    for (mut start, end, function) in raw {
        if out.len() >= budget.max_spans {
            break;
        }
        if let Some(last) = out.last_mut() {
            if start < last.end {
                if end <= last.end {
                    continue;
                }
                start = last.end;
            }
            if last.end == start && last.function == function {
                last.end = end;
                continue;
            }
        }
        out.push(SymtabSpan {
            start,
            end,
            function,
        });
    }
    out
}

#[cfg(test)]
mod bounds_tests {
    use super::*;

    #[test]
    fn inline_chains_rejects_out_of_order_parent_and_out_of_bounds_id_without_panicking() {
        let mut chains = InlineChains::default();
        let frame = InlineFrame {
            function: 1,
            call_file: 0,
            call_line: 10,
        };
        // Parent id >= next node id must return MalformedIndex error rather than asserting.
        assert!(matches!(
            chains.intern(frame, Some(ChainId(0))),
            Err(SymbolError::MalformedIndex(_))
        ));
        assert!(matches!(
            chains.intern(frame, Some(ChainId(99))),
            Err(SymbolError::MalformedIndex(_))
        ));

        let root = chains.intern(frame, None).expect("intern root");
        assert_eq!(chains.frames(root).expect("valid root").len(), 1);
        assert!(matches!(
            chains.frames(ChainId(42)),
            Err(SymbolError::MalformedIndex(_))
        ));

        // Depth mismatch during span resolution must return Err rather than assert_eq! panic.
        let dwarf = DwarfRanges {
            ranges: vec![RawRange {
                start: 0x1000,
                end: 0x1010,
                depth: 99, // mismatched against root chain depth of 1
                order: 0,
                chain: root,
            }],
            chains,
        };
        assert!(matches!(
            flatten_dwarf_spans(&dwarf, &ParseBudget::SERVER),
            Err(SymbolError::MalformedIndex(_))
        ));
    }
}
