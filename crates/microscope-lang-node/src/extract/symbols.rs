//! Unified ELF + Mach-O symbol lookup, section reading, and `cpp_demangle`
//! canonical C++ signature matching for V8 and Node.js extractors.

use microscope_core::demangle::{Clue, demangle};
use object::{
    BinaryFormat, Object, ObjectSection, ObjectSymbol, SectionFlags, SectionKind, SymbolKind,
};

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
        .replace("std::__1::", "std::")
        .replace("__siginfo", "siginfo_t")
        .replace("unsigned long long", "unsigned long")
        .replace("(anonymous namespace)::", "_GLOBAL__N_1::");

    // Collapse nested `> >` template closings into `>>`.
    while s.contains("> >") {
        s = s.replace("> >", ">>");
    }

    // Normalize `std::basic_string<char, std::char_traits<char>, std::allocator<char>>`
    // and `std::string` to the compact `std::string` form.
    s = s.replace(
        "std::basic_string<char, std::char_traits<char>, std::allocator<char>>",
        "std::string",
    );
    s
}

/// Returns `true` if `raw_mangled` (ELF or Mach-O) demangles to `canonical`
/// after ABI normalization, pre-filtering cheaply with `clue`.
#[must_use]
pub fn matches_cpp(raw_mangled: &str, clue: &str, canonical: &str) -> bool {
    if !raw_mangled.contains(clue) && !Clue::of(clue).is_in(raw_mangled) {
        return false;
    }
    let Some(demangled) = demangle(raw_mangled) else {
        return false;
    };
    normalize_cpp(&demangled) == canonical
}

/// Looks up a text or data symbol definition by exact stripped name (`sym_name`).
#[must_use]
pub fn find_named(object: &object::File<'_>, name: &str) -> Option<(u64, u64)> {
    object
        .symbols()
        .chain(object.dynamic_symbols())
        .find(|symbol| {
            symbol.is_definition() && symbol.name().is_ok_and(|raw| sym_name(object, raw) == name)
        })
        .map(|symbol| (symbol.address(), symbol.size()))
}

/// Looks up a unique text function definition by exact stripped name (`sym_name`).
#[must_use]
pub fn find_named_function(object: &object::File<'_>, name: &str) -> Option<(u64, u64)> {
    let mut found = None;
    for symbol in object.symbols().chain(object.dynamic_symbols()) {
        if !symbol.is_definition()
            || symbol
                .name()
                .ok()
                .is_none_or(|raw| sym_name(object, raw) != name)
        {
            continue;
        }
        let value = (symbol.address(), symbol.size());
        if symbol.kind() != SymbolKind::Text || found.is_some_and(|previous| previous != value) {
            return None;
        }
        found = Some(value);
    }
    found
}

/// Looks up a unique text function definition by either exact ELF/Mach-O mangled
/// name or ABI-normalized `cpp_demangle` canonical signature.
#[must_use]
pub fn find_cpp_function(
    object: &object::File<'_>,
    clue: &str,
    canonical: &str,
) -> Option<(u64, u64)> {
    let mut found = None;
    for symbol in object.symbols().chain(object.dynamic_symbols()) {
        if !symbol.is_definition() || symbol.kind() != SymbolKind::Text {
            continue;
        }
        let Ok(raw) = symbol.name() else {
            continue;
        };
        if !matches_cpp(raw, clue, canonical) {
            continue;
        }
        let value = (symbol.address(), symbol.size());
        if found.is_some_and(|previous| previous != value) {
            return None;
        }
        found = Some(value);
    }
    found
}

/// Returns the byte length of the function starting at `address`. On ELF, uses
/// `raw_size` when non-zero; on Mach-O (where `nlist_64` has no symbol sizes),
/// computes the distance to the next higher text symbol or section end.
#[must_use]
pub fn function_size(object: &object::File<'_>, address: u64, raw_size: u64) -> u64 {
    if raw_size > 0 {
        return raw_size;
    }
    let section_end = object
        .sections()
        .find_map(|section| {
            let start = section.address();
            let end = start.checked_add(section.size())?;
            (section.kind() == SectionKind::Text && (start..end).contains(&address)).then_some(end)
        })
        .unwrap_or(address);
    let next_sym = object
        .symbols()
        .chain(object.dynamic_symbols())
        .filter(|sym| {
            sym.is_definition()
                && sym.kind() == SymbolKind::Text
                && sym.address() > address
                && sym.address() <= section_end
        })
        .map(|sym| sym.address())
        .min()
        .unwrap_or(section_end);
    next_sym.saturating_sub(address)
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
        let allowed = match section.flags() {
            SectionFlags::Elf { sh_flags } => {
                let required = u64::from(object::elf::SHF_ALLOC)
                    | if text {
                        u64::from(object::elf::SHF_EXECINSTR)
                    } else {
                        0
                    };
                sh_flags & required == required
                    && (!text || sh_flags & u64::from(object::elf::SHF_WRITE) == 0)
            }
            SectionFlags::MachO { .. } => {
                if text {
                    section.kind() == SectionKind::Text
                } else {
                    matches!(
                        section.kind(),
                        SectionKind::Text
                            | SectionKind::Data
                            | SectionKind::ReadOnlyData
                            | SectionKind::ReadOnlyDataWithRel
                            | SectionKind::ReadOnlyString
                            | SectionKind::Other
                    )
                }
            }
            _ => false,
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
        assert_eq!(
            normalize_cpp(&demangle(gcc_url).expect("demangle gcc url")),
            normalize_cpp(&demangle(clang_url).expect("demangle clang url"))
        );
    }
}
