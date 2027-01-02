//! macOS `dyld_shared_cache` reader backed by read-only `mmap` (`AlignedBytes`).
//!
//! Maps the primary cache file and all split subcaches lazily via `mmap`
//! (`object::read::macho::DyldCache`), extracts image exports, `LC_FUNCTION_STARTS`,
//! sections, and unwind tables, and seals each requested dylib directly into the
//! standard `USCOPEIM` `ImageCache`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use object::read::macho::DyldCache;
use object::{Endianness, Object, ObjectSection, ObjectSegment};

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

    /// The images by their install paths, as there are thousands.
    images: HashMap<Box<str>, CachedImage>,
}

struct CachedImage {
    index: usize,

    /// Its unslid `__TEXT` address.
    address: u64,

    text_size: OnceLock<u64>,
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
        let cache = parse_cache(primary.as_bytes(), &sub_slices)?;
        let images = cache
            .images()
            .enumerate()
            .filter_map(|(index, image)| {
                let found = CachedImage {
                    index,
                    address: image.info().address.get(cache.endianness()),
                    text_size: OnceLock::new(),
                };
                Some((image.path().ok()?.into(), found))
            })
            .collect();

        Ok(Self {
            base_path: path.to_path_buf(),
            primary,
            subcaches,
            images,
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
        parse_cache(self.primary.as_bytes(), &sub_slices)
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
        self.images.get(image_path).map(|image| image.address)
    }

    /// Returns the unslid `__TEXT` `(vmaddr, vmsize)` of `image_path` in the
    /// shared cache, if present.
    #[must_use]
    pub fn image_text_range(&self, image_path: &str) -> Option<(u64, u64)> {
        let image = self.images.get(image_path)?;
        let size = *image.text_size.get_or_init(|| {
            self.with_image_object(image_path, text_range)
                .flatten()
                .map_or(0x1000, |range| range.end.get() - range.start.get())
        });
        Some((image.address, size))
    }

    /// Returns `(text_segment_vmaddr, Vec<(section_vmaddr, section_bytes)>)` for
    /// all `__text` sections of `image_path` inside the shared cache.
    #[must_use]
    pub fn image_text_sections(&self, image_path: &str) -> Option<SharedCacheText> {
        use object::{Object as _, ObjectSection as _, ObjectSegment as _};
        let cache = self.parse().ok()?;
        let image = cache.images().nth(self.images.get(image_path)?.index)?;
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
        let image = cache.images().nth(self.images.get(image_path)?.index)?;
        let obj = image.parse_object().ok()?;
        Some(f(&obj))
    }

    /// Loads one dylib image from the shared cache and seals it into `USCOPEIM`.
    pub fn load_image(&self, image_path: &str, id: ModuleImageId) -> Result<DebugInfo> {
        let cache = self.parse()?;
        let image = self
            .images
            .get(image_path)
            .and_then(|image| cache.images().nth(image.index))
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

fn parse_cache<'data>(
    primary: &'data [u8],
    subcaches: &[&'data [u8]],
) -> Result<DyldCache<'data, Endianness>> {
    let cache = DyldCache::<Endianness>::parse(primary, subcaches)
        .map_err(|error| cache_err(format!("malformed dyld shared cache: {error}")))?;
    // `object` 0.39 adds to these offsets unchecked when it looks up an address.
    if cache
        .mappings()
        .any(|mapping| mapping.file_offset().checked_add(mapping.size()).is_none())
    {
        return Err(cache_err(
            "malformed dyld shared cache: a mapping's file offsets overflow",
        ));
    }

    Ok(cache)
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

/// Where a cached library's code is. The cache moves a library's segments apart and puts
/// others between them, so a range of them all would hold those libraries' code too.
fn text_range(object: &object::File<'_>) -> Option<AddressRange<ImageAddress>> {
    let text = object
        .segments()
        .find(|segment| segment.name().ok().flatten() == Some("__TEXT"))?;
    let end = text.address().checked_add(text.size())?;
    (text.address() < end).then_some(AddressRange {
        start: ImageAddress::new(text.address()),
        end: ImageAddress::new(end),
    })
}

fn seal_dyld_image(path: &Path, object: &object::File<'_>, id: ModuleImageId) -> Result<DebugInfo> {
    let target = super::dwarf::target_description(object).map_err(Error::debug_info)?;
    let address_range = match text_range(object) {
        Some(range) => range,
        None => super::dwarf::image_address_range(object).map_err(Error::debug_info)?,
    };
    let binding = Binding {
        path: Arc::new(path.to_path_buf()),
        debug_path: None,
        id,
    };

    let cache = crate::cache::current();
    let cache_key = cache.map(|_| {
        let uuid = super::macho::object_build_id(object).unwrap_or_default();
        let path_bytes = path.as_os_str().as_encoded_bytes();
        crate::cache::Key::of(&[b"dyld-shared-cache-v2", &uuid, path_bytes])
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
    if let Ok(cache) = parse_cache(data, &[]) {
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

    #[test]
    fn a_mapping_whose_file_offsets_overflow_is_malformed() {
        const MAPPING_FILE_OFFSET: usize = 0x110;

        let mut bytes =
            include_bytes!("../../../../fuzz/corpus/dyld-cache/minimal_arm64e.dyldcache").to_vec();
        let cache = parse_cache(&bytes, &[]).unwrap();
        assert!(cache.images().next().unwrap().parse_object().is_ok());

        bytes[MAPPING_FILE_OFFSET..][..8].copy_from_slice(&u64::MAX.to_le_bytes());
        fuzz_dyld_cache(&bytes);
        assert!(parse_cache(&bytes, &[]).is_err());
    }

    fn macho_with(segments: &[(&str, u64, u64)]) -> Vec<u8> {
        use object::macho;

        let commands = segments.len() * 72;
        let mut data = Vec::new();
        for word in [
            macho::MH_MAGIC_64,
            macho::CPU_TYPE_ARM64,
            0,
            macho::MH_DYLIB,
            u32::try_from(segments.len()).unwrap(),
            u32::try_from(commands).unwrap(),
            0,
            0,
        ] {
            data.extend_from_slice(&word.to_le_bytes());
        }
        for &(name, address, size) in segments {
            data.extend_from_slice(&macho::LC_SEGMENT_64.to_le_bytes());
            data.extend_from_slice(&72_u32.to_le_bytes());
            let mut padded = [0_u8; 16];
            padded[..name.len()].copy_from_slice(name.as_bytes());
            data.extend_from_slice(&padded);
            for word in [address, size, 0, 0] {
                data.extend_from_slice(&word.to_le_bytes());
            }
            data.extend_from_slice(&[0; 16]);
        }
        data
    }

    #[test]
    fn a_cached_librarys_range_is_its_code_and_not_what_lies_between_its_segments() {
        let data = macho_with(&[
            ("__TEXT", 0x1_805c_0000, 0xb_4f28),
            ("__DATA", 0x1_e43f_2da0, 0x7758),
            ("__LINKEDIT", 0x2_d60f_c000, 0x63a1_4000),
        ]);
        let object = object::File::parse(data.as_slice()).expect("a Mach-O file");
        let range = text_range(&object).expect("its code");
        assert_eq!(
            (range.start.get(), range.end.get()),
            (0x1_805c_0000, 0x1_8067_4f28)
        );

        let data = macho_with(&[("__DATA", 0x1000, 0x1000)]);
        let object = object::File::parse(data.as_slice()).expect("a Mach-O file");
        assert_eq!(text_range(&object), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn system_libraries_beside_each_other_do_not_overlap() {
        let Some(cache) = SharedCache::open_system() else {
            return;
        };

        let mut ranges: Vec<_> = [
            "libcorecrypto",
            "libsystem_malloc",
            "libsystem_kernel",
            "libsystem_pthread",
            "libsystem_platform",
        ]
        .into_iter()
        .zip(1..)
        .map(|(name, id)| {
            let path = format!("/usr/lib/system/{name}.dylib");
            let info = cache
                .load_image(&path, ModuleImageId::new(id))
                .expect("a system library");
            let range = info.image.address_range();
            let size = range.end.get() - range.start.get();
            assert_eq!(
                cache.image_text_range(&path),
                Some((range.start.get(), size))
            );
            (range.start, range.end, name)
        })
        .collect();
        ranges.sort_unstable();
        for pair in ranges.windows(2) {
            assert!(pair[0].1 <= pair[1].0, "{pair:x?} overlap");
        }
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
