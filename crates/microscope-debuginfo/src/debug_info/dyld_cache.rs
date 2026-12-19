//! macOS `dyld_shared_cache` reader backed by read-only `mmap` (`AlignedBytes`).
//!
//! Maps the primary cache file and all split subcaches lazily via `mmap`
//! (`object::read::macho::DyldCache`), extracts image exports, `LC_FUNCTION_STARTS`,
//! sections, and unwind tables, and seals each requested dylib directly into the
//! standard `USCOPEIM` `ImageCache`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use object::read::macho::DyldCache;
use object::{Endianness, Object, ObjectSection};

use crate::debug_info::DebugInfo;
use crate::image::backing::AlignedBytes;
use crate::model::{Binding, ModuleMetadata};
use microscope_core::{
    AddressRange, DebugInformation, EmbeddedSymbolTable, Error, ImageAddress, ModuleImageId,
    Result, SymbolBinding, SymbolExtent, SymbolExtentProvenance, SymbolId, SymbolInfo, SymbolKind,
    SymbolTableSources,
};

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct DyldCacheError(String);

fn cache_err(msg: impl Into<String>) -> Error {
    Error::debug_info(DyldCacheError(msg.into()))
}

const SYSTEM_CACHE_PATHS: [&str; 2] = [
    "/System/Volumes/Preboot/Cryptexes/OS/System/Library/dyld/dyld_shared_cache_arm64e",
    "/System/Library/dyld/dyld_shared_cache_arm64e",
];

/// Read-only mapped macOS `dyld_shared_cache` (primary + split subcaches).
pub struct SharedCache {
    base_path: PathBuf,
    primary: AlignedBytes,
    subcaches: Vec<AlignedBytes>,
}

impl std::fmt::Debug for SharedCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedCache")
            .field("base_path", &self.base_path)
            .field("subcaches", &self.subcaches.len())
            .finish_non_exhaustive()
    }
}

/// Unslid `__TEXT` base address plus `(section_vmaddr, section_bytes)` pairs for
/// all `__text` sections of a dylib inside a `dyld_shared_cache`.
pub type SharedCacheText = (u64, Vec<(u64, Vec<u8>)>);

impl SharedCache {
    /// Opens and mmaps `path` and every split subcache named in its header.
    pub fn open(path: &Path) -> Result<Self> {
        let primary = map_file(path)?;
        let suffixes = DyldCache::<Endianness>::subcache_suffixes(primary.as_bytes())
            .map_err(|error| cache_err(format!("malformed dyld shared cache: {error}")))?;

        let mut subcaches = Vec::with_capacity(suffixes.len());
        let base_os = path.as_os_str();
        for suffix in suffixes {
            let mut sub_path = base_os.to_os_string();
            sub_path.push(&suffix);
            let sub_path = PathBuf::from(sub_path);
            subcaches.push(map_file(&sub_path)?);
        }

        // Validate that the primary + subcaches parse cleanly.
        let sub_slices: Vec<&[u8]> = subcaches.iter().map(AlignedBytes::as_bytes).collect();
        let _ = DyldCache::<Endianness>::parse(primary.as_bytes(), &sub_slices)
            .map_err(|error| cache_err(format!("malformed dyld shared cache: {error}")))?;

        Ok(Self {
            base_path: path.to_path_buf(),
            primary,
            subcaches,
        })
    }

    /// Opens the host macOS arm64e `dyld_shared_cache` from its standard system
    /// location, if present.
    #[must_use]
    pub fn open_system() -> Option<Self> {
        SYSTEM_CACHE_PATHS
            .iter()
            .map(Path::new)
            .find(|p| p.exists())
            .and_then(|p| Self::open(p).ok())
    }

    fn parse(&self) -> Result<DyldCache<'_, Endianness>> {
        let sub_slices: Vec<&[u8]> = self.subcaches.iter().map(AlignedBytes::as_bytes).collect();
        DyldCache::<Endianness>::parse(self.primary.as_bytes(), &sub_slices)
            .map_err(|error| cache_err(format!("malformed dyld shared cache: {error}")))
    }

    /// Lists all install paths contained in the shared cache.
    pub fn image_paths(&self) -> Result<Vec<String>> {
        let cache = self.parse()?;
        Ok(cache
            .images()
            .filter_map(|img| img.path().ok().map(str::to_owned))
            .collect())
    }

    /// Returns the unslid `__TEXT` address of `image_path` in the shared cache,
    /// if present.
    #[must_use]
    pub fn image_text_address(&self, image_path: &str) -> Option<u64> {
        let cache = self.parse().ok()?;
        let image = cache
            .images()
            .find(|img| img.path().ok() == Some(image_path))?;
        Some(image.info().address.get(cache.endianness()))
    }

    /// Returns the unslid `__TEXT` `(vmaddr, vmsize)` of `image_path` in the
    /// shared cache, if present.
    #[must_use]
    pub fn image_text_range(&self, image_path: &str) -> Option<(u64, u64)> {
        use object::ObjectSegment as _;
        let cache = self.parse().ok()?;
        let image = cache
            .images()
            .find(|img| img.path().ok() == Some(image_path))?;
        let base = image.info().address.get(cache.endianness());
        let Ok(obj) = image.parse_object() else {
            return Some((base, 0x1000));
        };
        for seg in obj.segments() {
            if seg.name().ok().flatten() == Some("__TEXT") && seg.size() > 0 {
                return Some((seg.address(), seg.size()));
            }
        }
        Some((base, 0x1000))
    }

    /// Returns `(text_segment_vmaddr, Vec<(section_vmaddr, section_bytes)>)` for
    /// all `__text` sections of `image_path` inside the shared cache.
    #[must_use]
    pub fn image_text_sections(&self, image_path: &str) -> Option<SharedCacheText> {
        use object::{Object as _, ObjectSection as _, ObjectSegment as _};
        let cache = self.parse().ok()?;
        let image = cache
            .images()
            .find(|img| img.path().ok() == Some(image_path))?;
        let obj = image.parse_object().ok()?;
        let text_vmaddr = obj
            .segments()
            .find(|s| s.name().ok().flatten() == Some("__TEXT"))
            .map_or_else(
                || image.info().address.get(cache.endianness()),
                |s| s.address(),
            );
        let mut sections = Vec::new();
        for section in obj.sections() {
            if section.name().ok() == Some("__text")
                && let Ok(data) = section.data()
            {
                sections.push((section.address(), data.to_vec()));
            }
        }
        Some((text_vmaddr, sections))
    }

    /// Invokes `f` with the parsed [`object::File`] of `image_path` inside the shared cache.
    pub fn with_image_object<T>(
        &self,
        image_path: &str,
        f: impl FnOnce(&object::File<'_>) -> T,
    ) -> Option<T> {
        let cache = self.parse().ok()?;
        let image = cache
            .images()
            .find(|img| img.path().ok() == Some(image_path))?;
        let obj = image.parse_object().ok()?;
        Some(f(&obj))
    }

    /// Loads one dylib image from the shared cache and seals it into `USCOPEIM`.
    pub fn load_image(&self, image_path: &str, id: ModuleImageId) -> Result<DebugInfo> {
        let cache = self.parse()?;
        let image = cache
            .images()
            .find(|img| img.path().ok() == Some(image_path))
            .ok_or_else(|| {
                cache_err(format!(
                    "image {image_path} was not found in {}",
                    self.base_path.display()
                ))
            })?;

        let object = image.parse_object().map_err(|error| {
            cache_err(format!(
                "could not parse {image_path} from dyld shared cache: {error}"
            ))
        })?;

        seal_dyld_image(Path::new(image_path), &object, id)
    }
}

fn map_file(path: &Path) -> Result<AlignedBytes> {
    let file = File::open(path).map_err(|error| {
        cache_err(format!(
            "failed to open dyld shared cache {}: {error}",
            path.display()
        ))
    })?;
    let meta = file.metadata().map_err(|error| {
        cache_err(format!(
            "failed to stat dyld shared cache {}: {error}",
            path.display()
        ))
    })?;
    let len = usize::try_from(meta.len()).map_err(|_| {
        cache_err(format!(
            "dyld shared cache {} is too large to map",
            path.display()
        ))
    })?;
    AlignedBytes::map(&file, len).map_err(|error| {
        cache_err(format!(
            "failed to map dyld shared cache {}: {error}",
            path.display()
        ))
    })
}

fn seal_dyld_image(path: &Path, object: &object::File<'_>, id: ModuleImageId) -> Result<DebugInfo> {
    let target = super::dwarf::target_description(object).map_err(Error::debug_info)?;
    let address_range = super::dwarf::image_address_range(object).map_err(Error::debug_info)?;
    let binding = Binding {
        path: Arc::new(path.to_path_buf()),
        debug_path: None,
        id,
    };

    let cache = crate::cache::current();
    let cache_key = cache.map(|_| {
        let uuid = super::macho::object_build_id(object).unwrap_or_default();
        let path_bytes = path.as_os_str().as_encoded_bytes();
        crate::cache::Key::of(&[b"dyld-shared-cache-v1", &uuid, path_bytes])
    });

    if let (Some(cache), Some(key)) = (cache, cache_key)
        && let crate::cache::Lookup::Hit { image, stamp } = cache.get(key)
    {
        match super::dwarf::bind(&binding, image, None) {
            Ok(info) => return Ok(info),
            Err(error) => {
                crate::cache::report(format_args!("{key} for {}: {error}", path.display()));
                cache.discard(key, &stamp);
            }
        }
    }

    let unwind = super::dwarf::load_unwind_info(
        object,
        None,
        target,
        Vec::new(),
        None,
        super::compressed::MOST_PER_FILE,
        false,
        &[],
    )
    .map_err(Error::debug_info)?;
    let unwind_ranges = unwind.function_ranges();

    let mut symbols = super::elf::load_symbols(object, None, &unwind_ranges);
    merge_dyld_exports(object, &unwind_ranges, &mut symbols.symbols);

    let metadata = ModuleMetadata {
        symbols: symbols.symbols,
        symbol_sources: SymbolTableSources {
            static_table: symbols.sources.static_table,
            dynamic_table: true,
            embedded_table: EmbeddedSymbolTable::Absent,
            runtime_function_table: EmbeddedSymbolTable::Absent,
        },
        unwind: Some(unwind),
        sections: super::elf::load_sections(object),
        thread_local_storage: super::elf::has_thread_local_storage(object),
        debug_information: DebugInformation::Absent,
        ..ModuleMetadata::default()
    };

    let tables = crate::model::seal(target, address_range, metadata)
        .map_err(|error| cache_err(error.to_string()))?;
    let (image, unkept) = if let (Some(cache), Some(key)) = (cache, cache_key) {
        match cache.put(key, &tables) {
            Ok(()) => match cache.get(key) {
                crate::cache::Lookup::Hit { image, .. } => (image, None),
                _ => (Arc::new(tables), None),
            },
            Err(error) => (
                Arc::new(tables),
                Some(crate::cache::unwritten(path, &error)),
            ),
        }
    } else {
        (Arc::new(tables), None)
    };

    super::dwarf::bind(&binding, image, unkept).map_err(Error::debug_info)
}

/// Merges Mach-O `LC_DYLD_EXPORTS_TRIE` exports and `LC_FUNCTION_STARTS` bounds
/// into the symbol list so shared-cache dylibs resolve exported symbols even
/// when local `nlist` entries live in the `.symbols` sidecar.
#[expect(
    clippy::too_many_lines,
    reason = "merges export trie entries, code-section bounds, and LC_FUNCTION_STARTS in one pass"
)]
fn merge_dyld_exports(
    object: &object::File<'_>,
    unwind_functions: &[AddressRange<ImageAddress>],
    symbols: &mut Vec<SymbolInfo>,
) {
    let Ok(exports) = object.exports() else {
        return;
    };
    if exports.is_empty() {
        return;
    }

    let code_sections: Vec<(u64, u64)> = object
        .sections()
        .filter_map(|section| {
            let is_code = match section.flags() {
                object::SectionFlags::MachO { flags } => {
                    super::macho::is_code_section_flags(flags)
                        || section.kind() == object::SectionKind::Text
                }
                _ => false,
            };
            if !is_code {
                return None;
            }
            let start = section.address();
            let end = start.checked_add(section.size())?;
            (start < end).then_some((start, end))
        })
        .collect();

    let mut code_starts: BTreeSet<u64> = symbols
        .iter()
        .filter(|sym| sym.extent.is_some())
        .map(|sym| sym.address.get())
        .collect();
    code_starts.extend(super::macho::function_starts(object));

    let mut unwind_ends: BTreeMap<u64, u64> = BTreeMap::new();
    for range in unwind_functions {
        let end = unwind_ends
            .entry(range.start.get())
            .or_insert_with(|| range.end.get());
        *end = (*end).min(range.end.get());
    }

    let mut existing: BTreeSet<(u64, Arc<str>)> = symbols
        .iter()
        .map(|sym| (sym.address.get(), Arc::clone(&sym.name)))
        .collect();

    let mut export_entries: Vec<(u64, Arc<str>)> = Vec::new();
    for export in exports {
        let addr = export.address();
        let clean = super::macho::strip_leading_underscore(export.name());
        if clean.is_empty() {
            continue;
        }
        let name: Arc<str> = Arc::from(String::from_utf8_lossy(clean));
        if code_sections
            .iter()
            .any(|&(start, end)| start <= addr && addr < end)
        {
            code_starts.insert(addr);
        }
        if existing.insert((addr, Arc::clone(&name))) {
            export_entries.push((addr, name));
        }
    }

    if export_entries.is_empty() {
        return;
    }

    for (addr, name) in export_entries {
        let code_sec = code_sections
            .iter()
            .copied()
            .find(|&(start, end)| start <= addr && addr < end);
        let (kind, extent) = if let Some((_sec_start, sec_end)) = code_sec {
            let after = addr.saturating_add(1);
            let mut end = sec_end;
            if let Some(&next) = code_starts.range(after..).next() {
                end = end.min(next);
            }
            if let Some((&next_u, _)) = unwind_ends.range(after..).next() {
                end = end.min(next_u);
            }
            if let Some(&u_end) = unwind_ends.get(&addr) {
                end = end.min(u_end);
            }
            let ext = (addr < end).then_some(SymbolExtent {
                range: AddressRange {
                    start: ImageAddress::new(addr),
                    end: ImageAddress::new(end),
                },
                provenance: SymbolExtentProvenance::Inferred,
            });
            (SymbolKind::Function, ext)
        } else {
            (SymbolKind::Data, None)
        };

        let role = super::roles::symbol_role(&name);
        symbols.push(SymbolInfo {
            id: SymbolId::new(0),
            address: ImageAddress::new(addr),
            kind,
            binding: SymbolBinding::Global,
            exported: true,
            role,
            name,
            extent,
            storage: None,
        });
    }

    symbols.sort_unstable_by(|a, b| (a.address, &a.name).cmp(&(b.address, &b.name)));
    for (idx, sym) in symbols.iter_mut().enumerate() {
        if let Ok(id) = u32::try_from(idx) {
            sym.id = SymbolId::new(id);
        }
    }
}

/// Fuzz entrypoint exercising `DyldCache` header/image parsing and export/function-start
/// extraction on untrusted bytes.
pub(crate) fn fuzz_dyld_cache(data: &[u8]) {
    let _ = DyldCache::<Endianness>::subcache_suffixes(data);
    if let Ok(cache) = DyldCache::<Endianness>::parse(data, &[]) {
        for image in cache.images().take(16) {
            let _ = image.path();
            if let Ok(obj) = image.parse_object() {
                let _ = super::macho::function_starts(&obj);
                let _ = obj.exports();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzz_dyld_cache_handles_arbitrary_inputs() {
        fuzz_dyld_cache(&[]);
        fuzz_dyld_cache(b"dyld_v1   arm64e\0");
        fuzz_dyld_cache(&[0_u8; 512]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn opens_system_dyld_cache_and_resolves_sigtramp_and_malloc() {
        let Some(cache) = SharedCache::open_system() else {
            return;
        };
        let t0 = std::time::Instant::now();
        let paths = cache.image_paths().expect("image paths");
        assert!(paths.len() > 100, "expected hundreds of cached dylibs");

        let platform = cache
            .load_image(
                "/usr/lib/system/libsystem_platform.dylib",
                ModuleImageId::new(1),
            )
            .expect("loads libsystem_platform.dylib");
        let sigtramp = platform
            .image
            .symbols()
            .find(|sym| sym.name() == "_sigtramp" || sym.name() == "sigtramp")
            .expect("_sigtramp present in libsystem_platform.dylib");
        assert_eq!(sigtramp.role(), microscope_core::CodeRole::SignalTrampoline);

        let libc = cache
            .load_image("/usr/lib/system/libsystem_c.dylib", ModuleImageId::new(2))
            .expect("loads libsystem_c.dylib");
        assert!(
            libc.image.symbols().any(|sym| sym.name() == "printf"),
            "printf present in libsystem_c.dylib"
        );
        let elapsed = t0.elapsed();
        assert!(
            elapsed.as_secs() < 5,
            "dyld shared cache load unexpectedly slow: {elapsed:?}"
        );
    }
}
