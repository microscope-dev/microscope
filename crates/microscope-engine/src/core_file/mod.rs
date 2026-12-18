//! Post-mortem core dump parsing (ELF and Mach-O), module file lookup, and
//! in-memory vDSO image extraction.

pub mod elf;
pub mod files;
pub mod post_mortem;
pub mod vdso;

pub use post_mortem::{PostMortemSession, open_core};

pub fn fuzz_core_dump(data: &[u8]) {
    elf::fuzz(data);
}
