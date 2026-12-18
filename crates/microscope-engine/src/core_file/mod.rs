//! Post-mortem core dump parsing (ELF and Mach-O), module file lookup, and
//! in-memory vDSO image extraction.

pub mod elf;
pub mod files;
pub mod vdso;
