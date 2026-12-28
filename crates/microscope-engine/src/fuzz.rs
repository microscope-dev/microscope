//! Fuzz harness entrypoints re-exported at the crate root for `fuzz/` targets.

use crate::{backend, core_file, debug_info, image};

#[doc(hidden)]
pub fn fuzz_core_dump(data: &[u8]) {
    backend::fuzz_core_dump(data);
}

#[doc(hidden)]
pub fn fuzz_macho_core(data: &[u8]) {
    core_file::fuzz_macho_core(data);
}

#[doc(hidden)]
pub fn fuzz_image(data: &[u8]) {
    image::fuzz::fuzz(data);
}

#[doc(hidden)]
pub fn fuzz_perf_records(data: &[u8]) {
    backend::perf::decode::fuzz(data);
}

#[doc(hidden)]
pub fn fuzz_dwarf_load(data: &[u8]) {
    debug_info::fuzz_dwarf_load(data);
}

#[doc(hidden)]
pub fn fuzz_elf_symbols(data: &[u8]) {
    debug_info::fuzz_elf_symbols(data);
}

#[doc(hidden)]
pub fn fuzz_gopclntab(data: &[u8]) {
    debug_info::fuzz_gopclntab(data);
}

#[doc(hidden)]
pub fn fuzz_js_source_map(data: &[u8]) {
    debug_info::fuzz_js_source_map(data);
}

#[doc(hidden)]
pub fn fuzz_macho_image(data: &[u8]) {
    debug_info::fuzz_macho_image(data);
}

#[doc(hidden)]
pub fn fuzz_macho_signature(data: &[u8]) {
    debug_info::fuzz_macho_signature(data);
}

#[doc(hidden)]
pub fn fuzz_debug_map(data: &[u8]) {
    debug_info::fuzz_debug_map(data);
}

#[doc(hidden)]
pub fn fuzz_dyld_cache(data: &[u8]) {
    debug_info::fuzz_dyld_cache(data);
}

#[doc(hidden)]
pub fn fuzz_compact_unwind(data: &[u8]) {
    debug_info::fuzz_compact_unwind(data);
}

#[doc(hidden)]
pub fn fuzz_mach_exception(data: &[u8]) {
    backend::fuzz_mach_exception(data);
}

#[doc(hidden)]
pub fn fuzz_darwin_syscall_stubs(data: &[u8]) {
    backend::fuzz_darwin_syscall_stubs(data);
}
