//! ELF/DWARF debug information, module images, unwinding,
//! disassembly, and the on-disk image cache.

#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

#[cfg(test)]
extern crate microscope_infra as microscope;

pub mod aarch64;
pub mod cache;
pub mod debug_info;
pub mod disassembly;
#[doc(hidden)]
pub mod dump;
pub mod extension;
pub mod image;
pub mod model {
    pub use microscope_core::model::*;
    mod image;
    pub use image::free;
    pub use image::{
        Binding, ModuleImage, ModuleMetadata, PackageInfo, SealError, SharedCodeAlias, ThreadLocal,
        seal,
    };
}
pub mod symbolize_line;
pub mod unwind;

pub(crate) mod profiler {
    pub use crate::symbolize_line::{
        OwnedLine, is_anonymous_callable, qualify_anonymous_callable, symbolize_lines,
    };
}

#[cfg(test)]
pub(crate) mod tools {
    pub use crate::dump;
}

#[cfg(test)]
mod test_memory;
#[cfg(test)]
mod test_scratch;
#[cfg(test)]
pub(crate) use microscope_primitives::test_strategies;

pub use disassembly::static_elf::{
    StaticDisassemblyTarget, disassemble_image, disassemble_inlined_symbol, static_module_snapshot,
    static_symbol_address, static_type_info,
};
pub use disassembly::{
    AssemblySyntax, BlockCompletion, BoundaryConflict, BoundaryEvidence, ContextShortfall,
    ControlFlow, DecodedInstruction, DisassembledFunction, DisassembledInstruction, Disassembly,
    DisassemblyBlock, DisassemblyQuery, DisassemblyRange, DisassemblyView, FunctionOrigin,
    IndirectTarget, InstructionContent, InstructionReference, InstructionReferenceKind,
    InstructionToken, InstructionTokenKind, MAX_BACKWARD_DISTANCE, MAX_FUNCTION_INSTRUCTIONS,
    TargetBoundary,
};
pub use extension::{ExtensionTag, ImageAugment, ImageExtension, RuntimeProbe};
pub use image::functions::{CodeInstance, Function};
pub use image::symbols::Symbol;
pub use model::{ModuleImage, ThreadLocal};

pub const SOURCES_DIGEST: &str = include_str!(concat!(env!("OUT_DIR"), "/sources_digest.txt"));

#[cfg(test)]
mod demangle_parity_tests {
    #[test]
    fn core_and_symbols_demangle_identically_across_rust_cpp_d_and_macho() {
        let cases = [
            "_RNvCsdHzz05DFzbQ_5crash9crash_now",
            "__RNvCsdHzz05DFzbQ_5crash9crash_now",
            "_ZN4core3fmt5write17h0123456789abcdefE",
            "__ZN4core3fmt5write17h0123456789abcdefE",
            "ZN4core3fmt5write17h0123456789abcdefE",
            "_ZNSt6thread6detachEv",
            "__ZNSt6thread6detachEv",
            "_Z3bazi.constprop.0",
            "__Z3bazi.constprop.0",
            "_Dmain",
            "__Dmain",
            "_D2rt6dmain212_d_run_main2UAAamPUQgZiZ6runAllMFZv",
            "__D2rt6dmain212_d_run_main2UAAamPUQgZiZ6runAllMFZv",
            "_D3std6socket9TcpSocket6__vtblZ",
            "_D3std10functional__T6safeOpVAyaa1_3cZ__TQuTmTiZQBbFNaNbNiNfKmKiZb",
            "_D3std",
            "_D3stdQz",
            "_DYNAMIC",
            "main",
            "_start",
            "_plain_c",
            "_Z",
            "__Z",
            "_ZZZZZZZZ",
            "",
        ];
        for raw in cases {
            let core_result = microscope_core::demangle::demangle(raw);
            let symbols_result = microscope_symbols::demangle_symbol_cow(raw);
            let expected = core_result.as_deref().unwrap_or(raw);
            assert_eq!(
                symbols_result.as_ref(),
                expected,
                "demangle drift between microscope-core and microscope-symbols for {raw:?}"
            );
        }

        let deep_cpp = format!("_Z1f{}i{}", "PFv".repeat(500), "E".repeat(500));
        assert_eq!(
            microscope_symbols::demangle_symbol_cow(&deep_cpp).as_ref(),
            microscope_core::demangle::demangle(&deep_cpp)
                .as_deref()
                .unwrap_or(&deep_cpp)
        );
        let deep_d = format!("_D1f{}v", "P".repeat(500));
        assert_eq!(
            microscope_symbols::demangle_symbol_cow(&deep_d).as_ref(),
            microscope_core::demangle::demangle(&deep_d)
                .as_deref()
                .unwrap_or(&deep_d)
        );
    }
}
