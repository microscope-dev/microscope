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
use microscope_runtimes::runtime_model::{RuntimeDescriptor, RuntimeImage, RuntimeModel, Unbound};

pub(crate) use microscope_primitives::span;
#[cfg(test)]
pub(crate) use microscope_primitives::test_strategies;
pub(crate) use microscope_runtimes::ExceptionStops;

pub use layout::{
    Constant, EVALUATION_LOOP, FREE_THREADED, Field, GENERATED_TABLE, MAX_STRUCTURE, PyVersion,
    PythonLayout, PythonRuntime, TAIL_CALL_PREFIX, TARGET_TABLE,
};
pub use runtime::{
    BOOTSTRAP_DIRECTORY_PREFIX, EXCEPTION_FILTERS, EarlyPythonNaming, SCRIPT_DIRECTORY_PREFIX,
    agent_bootstrap, agent_script, detect, is_agent_filename, is_script_filename, script_name,
};

/// Function-breakpoint prefix handled by the Python runtime.
pub const FUNCTION_PREFIX: &str = "py:";

/// Untags a CPython 3.14+ `_PyStackRef` word, clearing the low deferred-refcount
/// bit and returning `None` for null or non-pointer tag bits (`2` or `3`).
#[must_use]
pub const fn untag_stack_ref(bits: u64) -> Option<u64> {
    if (bits & 3) > 1 {
        return None;
    }
    let addr = bits & !1;
    if addr == 0 { None } else { Some(addr) }
}

/// Static runtime catalog metadata for CPython.
pub const RUNTIME_DESCRIPTOR: RuntimeDescriptor = RuntimeDescriptor {
    exception_filters: &EXCEPTION_FILTERS,
    task_noun: None,
    function_prefix: Some(FUNCTION_PREFIX),
    type_filtered_exception: Some(runtime::TYPE_FILTERED_EXCEPTION),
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

/// Returns the user-facing reason when `image` carries a Python runtime whose
/// frames cannot be read in this build (for example CPython 3.9–3.11,
/// free-threaded CPython 3.13, or `PyPy`).
#[must_use]
pub fn unsupported_python_layout(image: &ModuleImage) -> Option<Arc<str>> {
    if let Some(runtime) = runtime_from_image(image) {
        let Err(reason) = runtime.layout else {
            return None;
        };
        if runtime.version.0 == 0 {
            if let Some(version) = python_version_from_path(image.path()) {
                return Some(
                    format!(
                        "CPython {version} is not supported: microscope reads 3.12 through 3.15"
                    )
                    .into(),
                );
            }
            return Some(
                "CPython (< 3.11) is not supported: microscope reads 3.12 through 3.15".into(),
            );
        }
        return Some(reason);
    }

    let has_symbol = |name: &str| image.symbols_named(name).next().is_some();
    if has_symbol("PyPy_GetVersion")
        || has_symbol("_PyPy_GetVersion")
        || has_symbol("pypy_execute_source")
        || has_symbol("_pypy_execute_source")
    {
        return Some("PyPy is not supported: microscope reads CPython 3.12 through 3.15".into());
    }

    if (has_symbol("_PyRuntime") || has_symbol("__PyRuntime"))
        && (has_symbol("Py_GetVersion") || has_symbol("_Py_GetVersion"))
    {
        if let Some(version) = python_version_from_path(image.path()) {
            return Some(
                format!("CPython {version} is not supported: microscope reads 3.12 through 3.15")
                    .into(),
            );
        }
        return Some(
            "CPython (< 3.11) is not supported: microscope reads 3.12 through 3.15".into(),
        );
    }

    None
}

fn python_version_from_path(path: &Path) -> Option<String> {
    let text = path.to_string_lossy();
    for prefix in ["libpython", "cpython-", "python"] {
        let mut rest = text.as_ref();
        while let Some((_, after)) = rest.split_once(prefix) {
            if let Some(after_major) = after.strip_prefix("3.") {
                let minor_len = after_major.bytes().take_while(u8::is_ascii_digit).count();
                if let Some(minor) = after_major.get(..minor_len).filter(|s| !s.is_empty()) {
                    return Some(format!("3.{minor}"));
                }
            }
            rest = after;
        }
    }
    None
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
        assert_eq!(RUNTIME_DESCRIPTOR.exception_filters, &EXCEPTION_FILTERS);
    }

    #[test]
    fn python_version_from_path_parses_legacy_python_paths() {
        assert_eq!(
            python_version_from_path(Path::new("/usr/bin/python3.10")).as_deref(),
            Some("3.10")
        );
        assert_eq!(
            python_version_from_path(Path::new("/usr/lib/libpython3.9.so.1.0")).as_deref(),
            Some("3.9")
        );
        assert_eq!(
            python_version_from_path(Path::new(
                "/opt/cpython-3.11.17-linux-x86_64-gnu/bin/python3"
            ))
            .as_deref(),
            Some("3.11")
        );
        assert_eq!(
            python_version_from_path(Path::new("/usr/bin/python3")),
            None
        );
    }
}
