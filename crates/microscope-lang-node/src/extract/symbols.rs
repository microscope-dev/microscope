//! Single-pass ELF + Mach-O symbol index (`ExtractorSymbols`), section reading,
//! and `cpp_demangle` canonical C++ signature matching for V8 and Node.js extractors.

use std::collections::HashMap;

use microscope_core::demangle::{Clue, demangle};
use object::{
    BinaryFormat, Object, ObjectSection, ObjectSymbol, SectionFlags, SectionKind, SymbolKind,
};

/// Anonymous-namespace inspector agent registry symbols (`(mangled_name, is_vector)`).
pub(super) const REGISTRIES: [(&str, bool); 4] = [
    (
        "_ZN4node9inspector12_GLOBAL__N_1L22start_io_thread_agentsE",
        true,
    ),
    (
        "_ZN4node9inspector12_GLOBAL__N_122start_io_thread_agentsE",
        true,
    ),
    (
        "_ZN4node9inspector12_GLOBAL__N_1L21start_io_thread_asyncE",
        false,
    ),
    (
        "_ZN4node9inspector12_GLOBAL__N_121start_io_thread_asyncE",
        false,
    ),
];

/// Strips a single leading `'_'` from Mach-O symbol names so ELF and Mach-O
/// symbols compare identically (`v8dbg_*`, `Builtins_*`, `_ZN...`, etc.).
#[must_use]
pub fn sym_name<'a, R: object::ReadRef<'a>>(object: &object::File<'a, R>, raw: &'a str) -> &'a str {
    if object.format() == BinaryFormat::MachO {
        raw.strip_prefix('_').unwrap_or(raw)
    } else {
        raw
    }
}

/// Normalizes a `cpp_demangle` string so GCC (`libstdc++` `[abi:cxx11]`,
/// `std::__cxx11::`, `siginfo_t`) and Clang/Darwin (`libc++` `std::__1::`,
/// `__siginfo`) spellings compare identically.
#[must_use]
pub fn normalize_cpp(demangled: &str) -> String {
    let mut s = demangled
        .replace("[abi:cxx11]", "")
        .replace("std::__1::", "std::")
        .replace("std::__cxx11::", "std::")
        .replace("__siginfo", "siginfo_t")
        .replace("unsigned long long", "unsigned long")
        .replace("(anonymous namespace)::", "_GLOBAL__N_1::");

    while s.contains("> >") {
        s = s.replace("> >", ">>");
    }

    s.replace(
        "std::basic_string<char, std::char_traits<char>, std::allocator<char>>",
        "std::string",
    )
}

/// Returns `true` if `raw_mangled` (ELF or Mach-O) demangles to `canonical`
/// after ABI normalization, pre-filtering cheaply with `clue`.
#[cfg(test)]
#[must_use]
pub fn matches_cpp(raw_mangled: &str, clue: &str, canonical: &str) -> bool {
    matches_cpp_clue(raw_mangled, Clue::of(clue), canonical)
}

fn matches_cpp_clue(raw_mangled: &str, clue: Clue<'_>, canonical: &str) -> bool {
    if !clue.is_in(raw_mangled) {
        return false;
    }
    let Some(demangled) = demangle(raw_mangled) else {
        return false;
    };
    normalize_cpp(&demangled) == canonical
}

#[derive(Clone, Copy)]
struct NameEntry {
    first_def: (u64, u64),
    all_defs_agree: bool,
    unique_text_fn: Result<(u64, u64), ()>,
    has_text_at_first: bool,
}

/// Pre-indexed view of an ELF or Mach-O binary's symbol definitions and
/// executable text sections so V8/Node extractors scan the ~200,000-symbol
/// table once instead of ~35 times per binary.
pub(super) struct ExtractorSymbols<'a, 'data> {
    object: &'a object::File<'data>,
    by_name: HashMap<&'data str, NameEntry>,
    text_fns: Vec<(&'data str, &'data str, u64, u64)>,
    sorted_text_starts: Vec<u64>,
    text_sections: Vec<(u64, u64, &'data [u8])>,
}

impl<'a, 'data> ExtractorSymbols<'a, 'data> {
    #[must_use]
    pub fn new(object: &'a object::File<'data>) -> Self {
        let is_macho = object.format() == BinaryFormat::MachO;
        let mut by_name: HashMap<&'data str, NameEntry> = HashMap::new();
        let mut text_fns = Vec::new();
        let mut sorted_text_starts = Vec::new();

        for symbol in object.symbols().chain(object.dynamic_symbols()) {
            if !symbol.is_definition() {
                continue;
            }
            let Ok(raw) = symbol.name() else {
                continue;
            };
            let stripped = if is_macho {
                raw.strip_prefix('_').unwrap_or(raw)
            } else {
                raw
            };
            let addr = symbol.address();
            let size = symbol.size();
            let kind = symbol.kind();

            if kind == SymbolKind::Text {
                text_fns.push((raw, stripped, addr, size));
                sorted_text_starts.push(addr);
            }

            by_name
                .entry(stripped)
                .and_modify(|entry| {
                    if entry.first_def != (addr, size) {
                        entry.all_defs_agree = false;
                    }
                    entry.unique_text_fn = match entry.unique_text_fn {
                        Ok(prev) if kind == SymbolKind::Text && prev == (addr, size) => Ok(prev),
                        _ => Err(()),
                    };
                    if kind == SymbolKind::Text && entry.first_def.0 == addr {
                        entry.has_text_at_first = true;
                    }
                })
                .or_insert_with(|| NameEntry {
                    first_def: (addr, size),
                    all_defs_agree: true,
                    unique_text_fn: if kind == SymbolKind::Text {
                        Ok((addr, size))
                    } else {
                        Err(())
                    },
                    has_text_at_first: kind == SymbolKind::Text,
                });
        }

        sorted_text_starts.sort_unstable();
        sorted_text_starts.dedup();

        let text_sections = object
            .sections()
            .filter_map(|section| {
                if !is_immutable_text_section(&section) {
                    return None;
                }
                let start = section.address();
                let end = start.checked_add(section.size())?;
                let data = section.data().ok()?;
                Some((start, end, data))
            })
            .collect();

        Self {
            object,
            by_name,
            text_fns,
            sorted_text_starts,
            text_sections,
        }
    }

    #[must_use]
    pub const fn object(&self) -> &'a object::File<'data> {
        self.object
    }

    /// Looks up the first symbol definition by exact stripped name (`sym_name`).
    #[must_use]
    pub fn find_named(&self, name: &str) -> Option<(u64, u64)> {
        self.by_name.get(name).map(|entry| entry.first_def)
    }

    /// Looks up a symbol definition by exact stripped name, returning `Err(())`
    /// if multiple definitions disagree on `(address, size)`.
    pub fn find_unique_named(&self, name: &str) -> Result<Option<(u64, u64)>, ()> {
        match self.by_name.get(name) {
            None => Ok(None),
            Some(entry) if entry.all_defs_agree => Ok(Some(entry.first_def)),
            Some(_) => Err(()),
        }
    }

    /// Looks up a unique text function definition by exact stripped name.
    #[must_use]
    pub fn find_named_function(&self, name: &str) -> Option<(u64, u64)> {
        self.by_name.get(name)?.unique_text_fn.ok()
    }

    /// Returns `true` if a text symbol definition named `name` starts at `address`.
    #[must_use]
    pub fn has_text_symbol_at(&self, name: &str, address: u64) -> bool {
        if let Some(entry) = self.by_name.get(name)
            && entry.all_defs_agree
        {
            return entry.has_text_at_first && entry.first_def.0 == address;
        }
        self.text_fns
            .iter()
            .any(|&(_, stripped, addr, _)| stripped == name && addr == address)
    }

    /// Finds the first text function definition whose stripped name starts with `prefix`.
    #[must_use]
    pub fn find_function_prefix(&self, prefix: &str) -> Option<(u64, u64)> {
        self.text_fns
            .iter()
            .find(|&&(_, stripped, _, _)| stripped.starts_with(prefix))
            .map(|&(_, _, addr, size)| (addr, size))
    }

    /// Looks up a unique text function definition by ABI-normalized `cpp_demangle`
    /// canonical signature.
    #[must_use]
    pub fn find_cpp_function(&self, clue: &str, canonical: &str) -> Option<(u64, u64)> {
        let clue = Clue::of(clue);
        let mut found = None;
        for &(raw, _, addr, size) in &self.text_fns {
            if !matches_cpp_clue(raw, clue, canonical) {
                continue;
            }
            let value = (addr, size);
            if found.is_some_and(|previous| previous != value) {
                return None;
            }
            found = Some(value);
        }
        found
    }

    /// Returns the byte length of the function starting at `address`. On ELF,
    /// uses `raw_size` when non-zero; on Mach-O (`nlist_64` has no symbol sizes),
    /// computes the `O(log N)` distance to the next higher text symbol or section end.
    #[must_use]
    pub fn function_size(&self, address: u64, raw_size: u64) -> u64 {
        if raw_size > 0 {
            return raw_size;
        }
        let section_end = self
            .text_sections
            .iter()
            .find_map(|&(start, end, _)| (start..end).contains(&address).then_some(end))
            .unwrap_or(address);
        let idx = self.sorted_text_starts.partition_point(|&a| a <= address);
        let next_sym = self
            .sorted_text_starts
            .get(idx)
            .copied()
            .filter(|&a| a <= section_end)
            .unwrap_or(section_end);
        next_sym.saturating_sub(address)
    }

    /// Reads `length` bytes from an immutable executable text section at `address`.
    #[must_use]
    pub fn text_bytes(&self, address: u64, length: usize) -> Option<&'data [u8]> {
        self.text_sections.iter().find_map(|&(start, end, data)| {
            if !(start..end).contains(&address) {
                return None;
            }
            let at = usize::try_from(address - start).ok()?;
            data.get(at..at.checked_add(length)?)
        })
    }

    /// Reads up to `cap` bytes starting at `address` within its enclosing text section
    /// (allowing trailing truncation when the section ends within `cap` bytes).
    #[must_use]
    pub fn text_prefix(&self, address: u64, cap: usize) -> Option<&'data [u8]> {
        self.text_sections.iter().find_map(|&(start, end, data)| {
            if !(start..end).contains(&address) {
                return None;
            }
            let at = usize::try_from(address - start).ok()?;
            let limit = data.len().min(at.saturating_add(cap));
            data.get(at..limit)
        })
    }

    /// Reads bounded function bytes starting at `address` (`min(function_size, cap)`).
    #[must_use]
    pub fn function_bytes(&self, address: u64, raw_size: u64, cap: usize) -> Option<&'data [u8]> {
        let resolved = self.function_size(address, raw_size);
        let len = if resolved == 0 {
            cap
        } else {
            usize::try_from(resolved).ok()?.min(cap)
        };
        self.text_prefix(address, len)
    }
}

fn is_immutable_text_section<'a>(section: &impl ObjectSection<'a>) -> bool {
    match section.flags() {
        SectionFlags::Elf { sh_flags } => {
            let required = u64::from(object::elf::SHF_ALLOC | object::elf::SHF_EXECINSTR);
            sh_flags & required == required && sh_flags & u64::from(object::elf::SHF_WRITE) == 0
        }
        _ => section.kind() == SectionKind::Text,
    }
}

/// Looks up a unique text function definition by exact stripped name without a pre-built index.
#[cfg(test)]
#[must_use]
pub fn find_named_function(object: &object::File<'_>, name: &str) -> Option<(u64, u64)> {
    ExtractorSymbols::new(object).find_named_function(name)
}

/// Reads `length` bytes at virtual `address` from either an ELF or Mach-O image.
/// When `text == true`, restricts to immutable executable text sections.
#[must_use]
pub fn image_bytes<'a>(
    object: &'a object::File<'_>,
    address: u64,
    length: usize,
    text: bool,
) -> Option<&'a [u8]> {
    object.sections().find_map(|section| {
        let allowed = if text {
            is_immutable_text_section(&section)
        } else {
            match section.flags() {
                SectionFlags::Elf { sh_flags } => {
                    let required = u64::from(object::elf::SHF_ALLOC);
                    sh_flags & required == required
                }
                SectionFlags::MachO { .. } => matches!(
                    section.kind(),
                    SectionKind::Text
                        | SectionKind::Data
                        | SectionKind::ReadOnlyData
                        | SectionKind::ReadOnlyDataWithRel
                        | SectionKind::ReadOnlyString
                        | SectionKind::Other
                ),
                _ => false,
            }
        };
        if !allowed {
            return None;
        }
        let offset = usize::try_from(address.checked_sub(section.address())?).ok()?;
        section
            .data()
            .ok()?
            .get(offset..offset.checked_add(length)?)
    })
}

/// Checks whether `[address, address + length)` lies in an 8-byte-aligned
/// writable data/bss section (supporting both ELF and Mach-O).
pub fn is_writable_data(object: &object::File<'_>, address: u64, length: u64) -> bool {
    let Some(end) = address.checked_add(length) else {
        return false;
    };
    address.is_multiple_of(8)
        && object.sections().any(|section| {
            let is_writable = match section.flags() {
                SectionFlags::Elf { sh_flags } => {
                    let req = u64::from(object::elf::SHF_ALLOC | object::elf::SHF_WRITE);
                    sh_flags & req == req && sh_flags & u64::from(object::elf::SHF_EXECINSTR) == 0
                }
                SectionFlags::MachO { .. } => matches!(
                    section.kind(),
                    SectionKind::Data | SectionKind::UninitializedData
                ),
                _ => false,
            };
            is_writable
                && address >= section.address()
                && section
                    .address()
                    .checked_add(section.size())
                    .is_some_and(|limit| end <= limit)
        })
}

#[cfg(test)]
mod tests {
    use object::write::{Object as WriteObject, StandardSection, Symbol, SymbolSection};
    use object::{Architecture, Endianness, SymbolFlags, SymbolScope};

    use super::*;

    #[test]
    fn normalizes_gcc_libstdcxx_and_clang_libcxx_signatures_identically() {
        let gcc = "_ZN4node9inspector5Agent5StartERKNSt7__cxx1112basic_stringIcSt11char_traitsIcESaIcEEERKNS_12DebugOptionsESt10shared_ptrINS_15ExclusiveAccessINS_8HostPortENS_9MutexBaseINS_16LibuvMutexTraitsEEEEEEb";
        let clang = "__ZN4node9inspector5Agent5StartERKNSt3__112basic_stringIcNS2_11char_traitsIcEENS2_9allocatorIcEEEERKNS_12DebugOptionsENS2_10shared_ptrINS_15ExclusiveAccessINS_8HostPortENS_9MutexBaseINS_16LibuvMutexTraitsEEEEEEEb";
        let n_gcc = normalize_cpp(&demangle(gcc).expect("demangle gcc"));
        let n_clang = normalize_cpp(&demangle(clang).expect("demangle clang"));
        assert_eq!(n_gcc, n_clang);

        let gcc_sig = "_ZN4node9inspector12_GLOBAL__N_119StartIoThreadWakeupEiP9siginfo_tPv";
        let clang_sig = "__ZN4node9inspector12_GLOBAL__N_119StartIoThreadWakeupEiP9__siginfoPv";
        assert_eq!(
            normalize_cpp(&demangle(gcc_sig).expect("demangle gcc sig")),
            normalize_cpp(&demangle(clang_sig).expect("demangle clang sig"))
        );

        let gcc_url = "_ZNK4node9inspector5Agent8GetWsUrlB5cxx11Ev";
        let clang_url = "__ZNK4node9inspector5Agent8GetWsUrlEv";
        assert!(matches_cpp(
            gcc_url,
            "GetWsUrl",
            "node::inspector::Agent::GetWsUrl() const"
        ));
        assert!(matches_cpp(
            clang_url,
            "GetWsUrl",
            "node::inspector::Agent::GetWsUrl() const"
        ));
    }

    #[test]
    fn extractor_symbols_indexes_macho_zero_size_functions_and_detects_disagreement() {
        let mut writer = WriteObject::new(
            BinaryFormat::MachO,
            Architecture::Aarch64,
            Endianness::Little,
        );
        let text = writer.section_id(StandardSection::Text);
        // 3 functions: `_alpha` at +0 (8 bytes), `_alpha_alias` at +0, `_beta` at +8 (12 bytes), `_dup` at +8 and +12.
        writer.append_section_data(text, &[0x1f, 0x20, 0x03, 0xd5].repeat(5), 4);
        // `object::write` applies Mach-O's leading-underscore mangling automatically.
        for (name, offset) in [
            (b"alpha".as_slice(), 0_u64),
            (b"alpha_alias".as_slice(), 0),
            (b"beta".as_slice(), 8),
            (b"dup".as_slice(), 8),
            (b"dup".as_slice(), 12),
        ] {
            writer.add_symbol(Symbol {
                name: name.to_vec(),
                value: offset,
                size: 0,
                kind: SymbolKind::Text,
                scope: SymbolScope::Linkage,
                weak: false,
                section: SymbolSection::Section(text),
                flags: SymbolFlags::None,
            });
        }
        let bytes = writer.write().expect("write synthetic Mach-O");
        let parsed = object::File::parse(bytes.as_slice()).expect("parse Mach-O");
        let syms = ExtractorSymbols::new(&parsed);

        let (alpha_addr, alpha_raw_sz) = syms.find_named_function("alpha").expect("alpha");
        assert_eq!(syms.function_size(alpha_addr, alpha_raw_sz), 8);

        let (beta_addr, beta_raw_sz) = syms.find_named_function("beta").expect("beta");
        assert_eq!(syms.function_size(beta_addr, beta_raw_sz), 4); // next start is `_dup` at +12

        // Ambiguous `_dup` must be rejected by both `find_named_function` and `find_unique_named`.
        assert!(syms.find_named_function("dup").is_none());
        assert!(syms.find_unique_named("dup").is_err());
    }
}
