//! Shared companion-library ABI constants and `(ObjectFormat, Architecture)`
//! dispatch for the in-process Python `sys.monitoring` agent.

use microscope_core::{Architecture, ObjectFormat, TargetDescription};

pub const SYMBOL: &str = "microscope_python_hook";
pub const TRAP_SYMBOL: &str = "microscope_python_trap";
pub const SEQUENCE_SYMBOL: &str = "microscope_python_sequence";
pub const CONTROL_SYMBOL: &str = "microscope_python_control";
pub const STATE_SYMBOL: &str = "microscope_python_state";
pub const CONTROL_HEADER: usize = 32;
pub const CONTROL_CAPACITY: u32 = 64 * 1024;
pub const CONTROL_SIZE: usize = CONTROL_HEADER + CONTROL_CAPACITY as usize;
pub const STATE_SIZE: usize = 32;
pub const CONTROL_MAGIC: &[u8; 8] = b"MICPYC02";

const _: () = assert!(
    CONTROL_MAGIC.len() == 8 && CONTROL_MAGIC.len() + 8 + 4 + 4 + 8 == CONTROL_HEADER,
    "the header holds 8-byte magic, 64-bit sequence, 32-bit length, 32-bit capacity, and 8 reserved bytes"
);

/// Returns `true` when Microscope can synthesize a companion hook shared
/// library matching `target`'s container format and CPU architecture.
#[must_use]
pub const fn is_supported(target: TargetDescription) -> bool {
    matches!(
        (target.object_format(), target.architecture),
        (ObjectFormat::Elf, Architecture::X86_64) | (ObjectFormat::MachO, Architecture::Aarch64)
    )
}

/// Synthesizes the companion shared library (`ELF` `.so` or `Mach-O` `.dylib`)
/// for `target`, or returns `None` when no companion generator exists for that
/// `(ObjectFormat, Architecture)` pair.
#[must_use]
pub fn library_for(target: TargetDescription) -> Option<Vec<u8>> {
    match (target.object_format(), target.architecture) {
        (ObjectFormat::Elf, Architecture::X86_64) => Some(super::hook::library()),
        (ObjectFormat::MachO, Architecture::Aarch64) => Some(super::hook_macho::library()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatches_companion_library_by_object_format_and_architecture() {
        let linux_x86 = TargetDescription::X86_64;
        assert!(is_supported(linux_x86));
        let elf = library_for(linux_x86).expect("Linux x86_64 ELF hook");
        assert!(elf.starts_with(b"\x7fELF"));

        let macos_arm64 = TargetDescription::AARCH64_MACOS;
        assert!(is_supported(macos_arm64));
        let macho = library_for(macos_arm64).expect("macOS arm64 Mach-O hook");
        assert_eq!(&macho[..4], &0xfeed_facf_u32.to_le_bytes());

        // Linux arm64 and macOS x86_64 must never receive an incompatible binary.
        let linux_arm64 = TargetDescription::AARCH64_LINUX;
        assert!(!is_supported(linux_arm64));
        assert!(library_for(linux_arm64).is_none());

        let macos_x86 = TargetDescription::X86_64_MACOS;
        assert!(!is_supported(macos_x86));
        assert!(library_for(macos_x86).is_none());
    }
}
