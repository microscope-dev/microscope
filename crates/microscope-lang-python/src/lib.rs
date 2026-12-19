//! CPython ELF/DWARF layout extraction, load-time [`ImageExtension`], and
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

use microscope_core::ImageAddress;
use microscope_debuginfo::{ExtensionTag, ImageAugment, ImageExtension, ModuleImage, RuntimeProbe};
use microscope_runtimes::runtime_model::{RuntimeImage, RuntimeModel, Unbound};

pub(crate) use microscope_primitives::span;
#[cfg(test)]
pub(crate) use microscope_primitives::test_strategies;
pub(crate) use microscope_runtimes::ExceptionStops;

pub(crate) mod image {
    pub use crate::layout as python;
}

pub use layout::{
    Constant, EVALUATION_LOOP, FREE_THREADED, Field, GENERATED_TABLE, MAX_STRUCTURE, PyVersion,
    PythonLayout, PythonRuntime, TAIL_CALL_PREFIX, TARGET_TABLE,
};
pub use runtime::{
    BOOTSTRAP_DIRECTORY_PREFIX, EXCEPTION_FILTERS, EarlyPythonNaming, SCRIPT_DIRECTORY_PREFIX,
    agent_bootstrap, agent_script, detect, is_agent_filename, is_script_filename, script_name,
};

/// `USCOPEIM` extension tag for cached CPython runtime layouts.
pub const EXTENSION_TAG: ExtensionTag = ExtensionTag::new(*b"PYTHON01");

/// `sitecustomize.py` launch hook injected by the debugger when starting Python targets.
pub const LAUNCH_SCRIPT: &str = include_str!("runtime/launch.py");

const SOURCES_DIGEST: &str = include_str!(concat!(env!("OUT_DIR"), "/sources_digest.txt"));

/// Load-time `microscope-debuginfo` extension for CPython binaries and `_asyncio`.
#[derive(Debug, Default)]
pub struct PythonImageExtension;

impl ImageExtension for PythonImageExtension {
    fn tag(&self) -> ExtensionTag {
        EXTENSION_TAG
    }

    fn schema_digest(&self) -> u128 {
        let mut input = Vec::with_capacity(SOURCES_DIGEST.len() + 24);
        input.extend_from_slice(b"microscope-lang-python-v1\0");
        input.extend_from_slice(SOURCES_DIGEST.as_bytes());
        input.extend_from_slice(&(Field::COUNT as u64).to_le_bytes());
        input.extend_from_slice(&(Constant::COUNT as u64).to_le_bytes());
        twox_hash::XxHash3_128::oneshot(&input)
    }

    fn is_runtime_binary(&self, probe: &dyn RuntimeProbe) -> bool {
        probe.has_nonempty_section(".PyRuntime")
            || probe.has_nonempty_section("PyRuntime")
            || (probe.strtab_might_contain(b"Py_InitializeEx")
                && probe.has_symbol("Py_InitializeEx", true))
            || (probe.strtab_might_contain(b"PyInit__asyncio")
                && probe.has_symbol("PyInit__asyncio", true))
    }

    fn augment(
        &self,
        object: &object::File<'_>,
        _debug_object: Option<&object::File<'_>>,
        augment: &mut ImageAugment<'_>,
    ) -> Option<Vec<u8>> {
        if extract::carries_runtime(object) {
            augment.assign_roles(roles::cpython_role);
        }
        if extract::is_asyncio(object) {
            augment.assign_roles(roles::asyncio_role);
        }
        extract::runtime(object).map(|rt| rt.encode())
    }
}

/// Returns the load-time [`ImageExtension`] for CPython binaries.
#[must_use]
pub fn image_extension() -> Arc<dyn ImageExtension> {
    Arc::new(PythonImageExtension)
}

/// Decodes the cached [`PythonRuntime`] stored in `image`, if any.
#[must_use]
pub fn runtime_from_image(image: &ModuleImage) -> Option<PythonRuntime> {
    PythonRuntime::decode(image.extension(EXTENSION_TAG)?)
}

/// Decodes the cached [`PythonRuntime`] from a [`RuntimeImage`], if any.
#[must_use]
pub fn runtime_from_runtime_image(image: &dyn RuntimeImage) -> Option<PythonRuntime> {
    PythonRuntime::decode(image.extension(EXTENSION_TAG)?)
}

/// Looks up a pre-generated CPython layout by version name (used in tests).
#[must_use]
pub fn generated_python_layout(name: &str) -> Option<PythonLayout> {
    extract::generated(name)
}

pub type PythonEarlyRuntime = (PythonRuntime, Option<ImageAddress>);

/// Reads CPython runtime metadata directly from an ELF or Mach-O (thin or universal) file on disk.
#[must_use]
pub fn python_runtime(path: &Path) -> Option<PythonRuntime> {
    let file = microscope_debuginfo::debug_info::elf_file::SymbolReader::new(
        std::fs::File::open(path).ok()?,
    );
    let object = microscope_debuginfo::debug_info::macho::parse_native_read_ref(&file).ok()?;
    extract::runtime(&object)
}

/// Reads CPython runtime metadata and `PyCode_Type` directly from an ELF or Mach-O file on disk.
#[must_use]
pub fn python_early_runtime(path: &Path) -> Option<PythonEarlyRuntime> {
    let file = microscope_debuginfo::debug_info::elf_file::SymbolReader::new(
        std::fs::File::open(path).ok()?,
    );
    let object = microscope_debuginfo::debug_info::macho::parse_native_read_ref(&file).ok()?;
    extract::early_runtime(&object)
}

/// Detects a CPython runtime model on `image`, if present.
#[must_use]
pub fn detect_model(
    image: &Arc<dyn RuntimeImage + Send + Sync>,
) -> Option<Result<Arc<dyn RuntimeModel>, Unbound>> {
    detect(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeProbe {
        sections: &'static [&'static str],
        symbols: &'static [&'static str],
    }

    impl RuntimeProbe for FakeProbe {
        fn has_nonempty_section(&self, name: &str) -> bool {
            self.sections.contains(&name)
        }
        fn strtab_might_contain(&self, needle: &[u8]) -> bool {
            let Ok(s) = std::str::from_utf8(needle) else {
                return false;
            };
            self.symbols.iter().any(|sym| sym.contains(s))
        }
        fn has_symbol(&self, name: &str, _defined_only: bool) -> bool {
            self.symbols.contains(&name)
        }
    }

    #[test]
    fn macho_pyruntime_and_py_initialize_are_detected_as_runtime_binaries() {
        let ext = PythonImageExtension;
        assert!(ext.is_runtime_binary(&FakeProbe {
            sections: &["PyRuntime"],
            symbols: &[],
        }));
        assert!(ext.is_runtime_binary(&FakeProbe {
            sections: &[],
            symbols: &["Py_InitializeEx"],
        }));
        assert!(!ext.is_runtime_binary(&FakeProbe {
            sections: &["__text"],
            symbols: &["main"],
        }));
        assert_eq!(
            EXCEPTION_FILTERS,
            microscope_runtimes::runtime_model::PYTHON_EXCEPTION_FILTERS
        );
    }
}
