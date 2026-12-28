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
        Binding, ModuleImage, ModuleMetadata, PackageInfo, SealError, ThreadLocal, seal,
    };
}
pub mod symbolize_line;
pub mod unwind;

pub(crate) mod profiler {
    pub use crate::symbolize_line::{
        OwnedLine, is_anonymous_callable, qualify_anonymous_callable, symbolize_lines,
    };
}

#[allow(unused_imports)]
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
