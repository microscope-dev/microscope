//! Load-time extension hook for language runtimes stored inside `USCOPEIM`.
//!
//! Language crates (such as `microscope-lang-python` and `microscope-lang-node`)
//! implement [`ImageExtension`] to inspect ELF binaries during module loading,
//! classify runtime [`CodeRole`]s, recover stripped TLS symbols, request
//! runtime unwind frame proving, and emit self-contained extension payloads
//! stored in `USCOPEIM` and indexed by [`ExtensionTag`].

use std::collections::BTreeMap;
use std::sync::Arc;

use object::{Object as _, ObjectSection as _, ObjectSymbol as _};

use crate::ThreadLocal;
use microscope_core::{AddressRange, CodeRole, FunctionInfo, ImageAddress, SymbolInfo};

/// Eight-byte identifier tagging an extension payload stored inside a `USCOPEIM` image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExtensionTag(pub [u8; 8]);

impl ExtensionTag {
    #[must_use]
    pub const fn new(bytes: [u8; 8]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(self) -> [u8; 8] {
        self.0
    }
}

/// Read-only view of an ELF binary's sections and symbols used by
/// [`ImageExtension::is_runtime_binary`] without forcing a full-file read during
/// recording-time profiling.
pub trait RuntimeProbe {
    fn has_nonempty_section(&self, name: &str) -> bool;

    fn strtab_might_contain(&self, needle: &[u8]) -> bool;

    fn has_symbol(&self, name: &str, definition_only: bool) -> bool;
}

impl<'data, R: object::ReadRef<'data>> RuntimeProbe for object::File<'data, R> {
    fn has_nonempty_section(&self, name: &str) -> bool {
        self.section_by_name(name)
            .is_some_and(|section| section.size() > 0)
    }

    fn strtab_might_contain(&self, needle: &[u8]) -> bool {
        crate::debug_info::elf::strtab_might_contain(self, needle)
    }

    fn has_symbol(&self, name: &str, definition_only: bool) -> bool {
        let is_macho = self.format() == object::BinaryFormat::MachO;
        self.symbols().chain(self.dynamic_symbols()).any(|symbol| {
            symbol
                .name()
                .is_ok_and(|raw| raw == name || (is_macho && raw.strip_prefix('_') == Some(name)))
                && (!definition_only || symbol.is_definition())
        })
    }
}

/// Mutable load-time context passed to [`ImageExtension::augment`].
pub struct ImageAugment<'a> {
    pub functions: &'a mut [FunctionInfo],
    pub symbols: &'a mut [SymbolInfo],
    pub thread_locals: &'a mut BTreeMap<Arc<str>, Result<ThreadLocal, Arc<str>>>,
}

impl ImageAugment<'_> {
    /// Classifies ordinary functions and symbols using `role`.
    pub fn assign_roles(&mut self, role: fn(&str) -> Option<CodeRole>) {
        for function in self.functions.iter_mut() {
            if function.role == CodeRole::Ordinary
                && let Some(assigned) = role(&function.name)
            {
                function.role = assigned;
            }
        }
        for symbol in self.symbols.iter_mut() {
            if symbol.role == CodeRole::Ordinary
                && let Some(assigned) = role(&symbol.name)
            {
                symbol.role = assigned;
            }
        }
    }
}

/// Load-time extension plugged into `microscope-debuginfo` module loading.
pub trait ImageExtension: Send + Sync + std::fmt::Debug {
    /// Unique 8-byte tag identifying this extension's payload inside `USCOPEIM`.
    fn tag(&self) -> ExtensionTag;

    /// Digest of this extension's extraction logic and payload schema.
    ///
    /// Mixed into [`crate::cache::Key`] so changes to extension extractors and
    /// loads with different extension sets never collide in `~/.cache/microscope`.
    fn schema_digest(&self) -> u128;

    /// Fast pre-check run before deferred profiling to bypass profile-only
    /// loading for binaries carrying a managed runtime.
    fn is_runtime_binary(&self, _probe: &dyn RuntimeProbe) -> bool {
        false
    }

    /// Returns address ranges of runtime-embedded builtins whose unwind frames
    /// should be proved via `x86_64::frames::runtime_frames` at load time.
    fn unwind_builtins(
        &self,
        _object: &object::File<'_>,
        _debug_object: Option<&object::File<'_>>,
    ) -> Vec<AddressRange<ImageAddress>> {
        Vec::new()
    }

    /// Returns address ranges of runtime-embedded continuation trampolines
    /// entered with an already-established frame pointer (`[rbp] = saved rbp`,
    /// `[rbp + 8] = return address`) rather than a `call`-pushed return address
    /// at `[rsp]` (e.g. V8 deoptimization interpreter entry trampolines).
    fn frame_pointer_builtins(
        &self,
        _object: &object::File<'_>,
        _debug_object: Option<&object::File<'_>>,
    ) -> Vec<AddressRange<ImageAddress>> {
        Vec::new()
    }

    /// Runs during full module loading to assign runtime [`CodeRole`]s, recover
    /// stripped TLS symbols, and optionally emit a self-contained payload stored
    /// in `USCOPEIM` under [`Self::tag`].
    fn augment(
        &self,
        _object: &object::File<'_>,
        _debug_object: Option<&object::File<'_>>,
        _augment: &mut ImageAugment<'_>,
    ) -> Option<Vec<u8>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::{ExtensionTag, ImageAugment, ImageExtension};
    use crate::cache::Key;
    use crate::model::{Binding, ModuleImage, ModuleMetadata, seal};
    use microscope_core::{AddressRange, ImageAddress, ModuleImageId, TargetDescription};

    #[derive(Debug)]
    struct DummyExtension {
        tag: ExtensionTag,
        digest: u128,
        payload: Vec<u8>,
    }

    impl ImageExtension for DummyExtension {
        fn tag(&self) -> ExtensionTag {
            self.tag
        }

        fn schema_digest(&self) -> u128 {
            self.digest
        }

        fn augment(
            &self,
            _object: &object::File<'_>,
            _debug_object: Option<&object::File<'_>>,
            _augment: &mut ImageAugment<'_>,
        ) -> Option<Vec<u8>> {
            Some(self.payload.clone())
        }
    }

    #[test]
    fn cache_key_changes_with_extension_set_and_schema_digest() {
        let base = Key::of(&[b"binary"]);
        let ext_v1: Arc<dyn ImageExtension> = Arc::new(DummyExtension {
            tag: ExtensionTag::new(*b"TESTEXT1"),
            digest: 1,
            payload: vec![1, 2, 3],
        });
        let ext_v2: Arc<dyn ImageExtension> = Arc::new(DummyExtension {
            tag: ExtensionTag::new(*b"TESTEXT1"),
            digest: 2,
            payload: vec![1, 2, 3],
        });
        let ext_other: Arc<dyn ImageExtension> = Arc::new(DummyExtension {
            tag: ExtensionTag::new(*b"TESTEXT2"),
            digest: 1,
            payload: vec![4],
        });

        let with_v1 = Key::of_with_extensions(&[b"binary"], &[Arc::clone(&ext_v1)]);
        let with_v2 = Key::of_with_extensions(&[b"binary"], &[Arc::clone(&ext_v2)]);
        let with_both_a =
            Key::of_with_extensions(&[b"binary"], &[Arc::clone(&ext_v1), Arc::clone(&ext_other)]);
        let with_both_b =
            Key::of_with_extensions(&[b"binary"], &[Arc::clone(&ext_other), Arc::clone(&ext_v1)]);

        assert_ne!(base, with_v1);
        assert_ne!(with_v1, with_v2);
        assert_ne!(with_v1, with_both_a);
        assert_eq!(with_both_a, with_both_b);
    }

    #[test]
    fn extension_payloads_round_trip_through_sealed_image() {
        let tag_a = ExtensionTag::new(*b"EXT_A001");
        let tag_b = ExtensionTag::new(*b"EXT_B002");
        let metadata = ModuleMetadata {
            extensions: vec![(tag_b, vec![9, 8, 7]), (tag_a, vec![1, 2, 3, 4])],
            ..ModuleMetadata::default()
        };

        let sealed = seal(
            TargetDescription::X86_64,
            AddressRange {
                start: ImageAddress::new(0x1000),
                end: ImageAddress::new(0x2000),
            },
            metadata,
        )
        .expect("seal succeeds");
        let image = ModuleImage::bind(
            &Binding {
                path: Arc::new(PathBuf::from("test")),
                debug_path: None,
                id: ModuleImageId::new(1),
            },
            Arc::new(sealed),
        )
        .expect("bind succeeds");

        assert_eq!(image.extension(tag_a), Some(&[1, 2, 3, 4][..]));
        assert_eq!(image.extension(tag_b), Some(&[9, 8, 7][..]));
        assert_eq!(image.extension(ExtensionTag::new(*b"MISSING!")), None);
    }
}
