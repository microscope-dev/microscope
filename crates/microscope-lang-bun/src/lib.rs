//! Bun and `JavaScriptCore` layout extraction, load-time [`ImageExtension`],
//! pure table decoders, and live frame reader for Microscope.

#![forbid(unsafe_code)]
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

pub mod decode;
pub mod extract;
pub mod layout;
pub mod reader;

use std::sync::Arc;

use microscope_core::CodeRole;
use microscope_debuginfo::{ExtensionTag, ImageAugment, ImageExtension, ModuleImage, RuntimeProbe};

pub use extract::{
    AotSymbol, BunRuntime, JitDumpSymbol, TargetOs, candidate_layouts, carries_runtime,
    lookup_layout, parse_aot_symbol, parse_jitdump_symbol,
};
pub use layout::{Arch, BunLayout, BunVersion, Constant, Field};
pub use reader::{
    BunFrameReader, Memory, NativeFrameInput, ResolvedBunFrame, ResolvedJsFunction, SampleRead,
};

/// `USCOPEIM` extension tag for cached Bun / `JavaScriptCore` runtime metadata.
pub const EXTENSION_TAG: ExtensionTag = ExtensionTag::new(*b"BUNJSC01");

const SOURCES_DIGEST: &str = include_str!(concat!(env!("OUT_DIR"), "/sources_digest.txt"));

/// Load-time `microscope-debuginfo` extension for Bun binaries and
/// `bun build --compile` executables.
#[derive(Debug, Default)]
pub struct BunImageExtension;

impl ImageExtension for BunImageExtension {
    fn tag(&self) -> ExtensionTag {
        EXTENSION_TAG
    }

    fn schema_digest(&self) -> u128 {
        let mut input = Vec::with_capacity(SOURCES_DIGEST.len() + 24);
        input.extend_from_slice(b"microscope-lang-bun-v1\0");
        input.extend_from_slice(SOURCES_DIGEST.as_bytes());
        input.extend_from_slice(&(Field::COUNT as u64).to_le_bytes());
        input.extend_from_slice(&(Constant::COUNT as u64).to_le_bytes());
        twox_hash::XxHash3_128::oneshot(&input)
    }

    fn is_runtime_binary(&self, probe: &dyn RuntimeProbe) -> bool {
        // Check cheap section-name / string-table markers for both Linux ELF
        // (1.4.5 and 1.5.0+) and macOS Mach-O Bun binaries.
        probe.strtab_might_contain(b"bun_builtins")
            || probe.strtab_might_contain(b"jsc_opcodes")
            || probe.strtab_might_contain(b"note.bun")
            || probe.strtab_might_contain(b"__BUN")
    }

    fn augment(
        &self,
        object: &object::File<'_>,
        debug_object: Option<&object::File<'_>>,
        augment: &mut ImageAugment<'_>,
    ) -> Option<Vec<u8>> {
        if !extract::carries_runtime(object) {
            return None;
        }
        augment.assign_roles(jsc_role);
        extract::runtime(object, debug_object).map(|rt| rt.encode())
    }
}

/// Classifies JSC interpreter and VM entry symbols so `--stacks code` can hide
/// runtime plumbing when a Bun debug file is loaded.
fn jsc_role(name: &str) -> Option<CodeRole> {
    (name.starts_with("llint_")
        || name.starts_with("vmEntryToJavaScript")
        || name.starts_with("vmEntryToNative")
        || name.starts_with("operation")
        || name.contains("JSC::Interpreter::execute")
        || name.contains("JSC::JITCode::execute")
        || name.contains("JSC::LLInt::"))
    .then_some(CodeRole::Interpreter)
}

/// Returns the load-time [`ImageExtension`] for Bun binaries.
#[must_use]
pub fn image_extension() -> Arc<dyn ImageExtension> {
    Arc::new(BunImageExtension)
}

/// Returns `true` when `image` carries Bun runtime metadata.
#[must_use]
pub fn is_bun(image: &ModuleImage) -> bool {
    image.extension(EXTENSION_TAG).is_some()
}

/// Decodes the cached [`BunRuntime`] stored in `image`, if any.
#[must_use]
pub fn runtime_from_image(image: &ModuleImage) -> Option<BunRuntime> {
    BunRuntime::decode(image.extension(EXTENSION_TAG)?)
}
