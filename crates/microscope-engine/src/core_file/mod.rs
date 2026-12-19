//! Post-mortem core dump parsing (ELF and Mach-O), module file lookup, and
//! in-memory vDSO image extraction.

pub mod elf;
pub mod files;
pub mod macho;
mod macho_modules;
#[cfg(test)]
mod macho_tests;
pub mod model;
pub mod post_mortem;
pub mod vdso;

pub use post_mortem::{PostMortemSession, open_core};

pub fn fuzz_core_dump(data: &[u8]) {
    elf::fuzz(data);
}

pub fn fuzz_macho_core(data: &[u8]) {
    macho::fuzz(data);
}
