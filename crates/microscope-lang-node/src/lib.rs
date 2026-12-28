//! V8 and Node.js ELF layout extraction, load-time [`ImageExtension`], and
//! [`RuntimeModel`] implementation for Microscope.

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

pub mod extract;
pub mod layout;
pub mod roles;
pub mod runtime;

use std::path::Path;
use std::sync::Arc;

use microscope_core::{AddressRange, ImageAddress};
use microscope_debuginfo::{
    ExtensionTag, ImageAugment, ImageExtension, ModuleImage, RuntimeProbe, ThreadLocal,
};
use microscope_runtimes::runtime_model::{RuntimeDescriptor, RuntimeImage, RuntimeModel, Unbound};

pub(crate) use microscope_primitives::span;
#[cfg(test)]
pub(crate) use microscope_primitives::test_strategies;
pub(crate) use microscope_runtimes::ExceptionStops;

pub use extract::is_v8;
pub use layout::{
    Builtin, CURRENT_ISOLATE, Constant, DYNAMIC_SYMBOLS, DispatchTable, EmbeddedBlob, Field,
    InspectorStartup, InspectorTargets, NODEDBG, NodeInspector, NodeRelease, NodeTasks, Numbers,
    ScopeInfoSlice, Slice, TooLarge, TranslationOpcode, Translations, UvPool, V8Layout, V8Runtime,
    V8Version, builtins, bytecode_sizes, scope_info_slice, suspend_generator,
};
pub use runtime::{
    EXCEPTION_FILTERS, EarlyV8Naming, SCRIPT_EXTENSIONS as JAVASCRIPT_EXTENSIONS, TASK_NOUN,
    detect, functions, inspector as inspector_protocol,
};

/// Function-breakpoint prefix handled by the Node/V8 runtime.
pub const FUNCTION_PREFIX: &str = "js:";

/// Reports whether a V8 tagged pointer word refers to a non-null `HeapObject`.
#[must_use]
pub const fn is_heap_object(word: u64, mask: u64, tag: u64) -> bool {
    (word & mask) == tag && word > tag
}

/// Static runtime catalog metadata for Node.js/V8.
pub const RUNTIME_DESCRIPTOR: RuntimeDescriptor = RuntimeDescriptor {
    exception_filters: &EXCEPTION_FILTERS,
    task_noun: Some(TASK_NOUN),
    function_prefix: Some(FUNCTION_PREFIX),
    type_filtered_exception: None,
};

/// `USCOPEIM` extension tag for cached V8/Node.js runtime layouts.
pub const EXTENSION_TAG: ExtensionTag = ExtensionTag::new(*b"V8NODE01");

/// Node.js preload hook injected by the debugger when launching Node targets.
pub const PRELOAD_SCRIPT: &str = include_str!("runtime/preload.js");

const SOURCES_DIGEST: &str = include_str!(concat!(env!("OUT_DIR"), "/sources_digest.txt"));

/// Load-time `microscope-debuginfo` extension for V8 and Node.js binaries.
#[derive(Debug, Default)]
pub struct NodeImageExtension;

impl ImageExtension for NodeImageExtension {
    fn tag(&self) -> ExtensionTag {
        EXTENSION_TAG
    }

    fn schema_digest(&self) -> u128 {
        let mut input = Vec::with_capacity(SOURCES_DIGEST.len() + 24);
        input.extend_from_slice(b"microscope-lang-node-v1\0");
        input.extend_from_slice(SOURCES_DIGEST.as_bytes());
        input.extend_from_slice(&(Field::COUNT as u64).to_le_bytes());
        input.extend_from_slice(&(Constant::COUNT as u64).to_le_bytes());
        twox_hash::XxHash3_128::oneshot(&input)
    }

    fn is_runtime_binary(&self, probe: &dyn RuntimeProbe) -> bool {
        probe.strtab_might_contain(extract::FRAME_FUNCTION_OFFSET.as_bytes())
            && probe.has_symbol(extract::FRAME_FUNCTION_OFFSET, false)
    }

    fn unwind_builtins(
        &self,
        object: &object::File<'_>,
        debug_object: Option<&object::File<'_>>,
    ) -> Vec<AddressRange<ImageAddress>> {
        let ranges = extract::builtin_ranges(object);
        if !ranges.is_empty() {
            return ranges;
        }
        debug_object
            .map(extract::builtin_ranges)
            .unwrap_or_default()
    }

    fn frame_pointer_builtins(
        &self,
        object: &object::File<'_>,
        debug_object: Option<&object::File<'_>>,
    ) -> Vec<AddressRange<ImageAddress>> {
        let ranges = extract::frame_pointer_builtin_ranges(object);
        if !ranges.is_empty() {
            return ranges;
        }
        debug_object
            .map(extract::frame_pointer_builtin_ranges)
            .unwrap_or_default()
    }

    fn augment(
        &self,
        object: &object::File<'_>,
        _debug_object: Option<&object::File<'_>>,
        augment: &mut ImageAugment<'_>,
    ) -> Option<Vec<u8>> {
        if extract::carries_runtime(object) {
            augment.assign_roles(roles::v8_role);
        }
        extract::add_thread_locals(object, augment.thread_locals);
        extract::runtime(object).and_then(|rt| rt.encode().ok())
    }
}

/// Returns the load-time [`ImageExtension`] for V8 and Node.js binaries.
#[must_use]
pub fn image_extension() -> Arc<dyn ImageExtension> {
    Arc::new(NodeImageExtension)
}

/// Decodes the cached [`V8Runtime`] stored in `image`, if any.
#[must_use]
pub fn runtime_from_image(image: &ModuleImage) -> Option<V8Runtime> {
    V8Runtime::decode(image.extension(EXTENSION_TAG)?).ok()
}

/// Decodes the cached [`V8Runtime`] from a [`RuntimeImage`], if any.
#[must_use]
pub fn runtime_from_runtime_image(image: &dyn RuntimeImage) -> Option<V8Runtime> {
    V8Runtime::decode(image.extension(EXTENSION_TAG)?).ok()
}

pub type V8EarlyRuntime = (
    V8Runtime,
    Option<Result<ThreadLocal, Arc<str>>>,
    Option<AddressRange<ImageAddress>>,
);

/// Reads V8 runtime metadata, isolate TLS location, and builtin bounds directly from disk.
#[must_use]
pub fn v8_early_runtime(path: &Path) -> Option<V8EarlyRuntime> {
    let file = microscope_debuginfo::debug_info::elf_file::SymbolReader::new(
        std::fs::File::open(path).ok()?,
    );
    let object = microscope_debuginfo::debug_info::macho::parse_native_read_ref(&file).ok()?;
    extract::early_runtime(&object)
}

/// Detects a V8/Node.js runtime model on `image`, if present.
#[must_use]
pub fn detect_model(
    image: &Arc<dyn RuntimeImage + Send + Sync>,
) -> Option<Result<Arc<dyn RuntimeModel>, Unbound>> {
    detect(image)
}
