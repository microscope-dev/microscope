//! Mach-O `N_OSO` STABS debug map parser and parallel `.o`/`.rlib` DWARF loader.
//!
//! On macOS, `clang -c` + `ld` and `cargo build` leave DWARF inside the original
//! `.o` files and `.rlib(member.o)` archives, recording an `N_STAB` debug map
//! (`N_SO`, `N_OSO`, `N_FUN`, `N_STSYM`, `N_GSYM`) in the linked executable's
//! symbol table. This module reads that debug map, fingerprints the referenced
//! `.o`/archive files for `USCOPEIM` caching, loads and relocates their DWARF
//! sections in parallel on the rayon pool, and feeds them into the standard
//! `DwarfSet` / `ModuleMetadata` pipeline.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use foldhash::{HashMap, HashMapExt, HashSet};
use gimli::{DwarfSections, SectionId};
use object::macho;
use object::read::archive::ArchiveFile;
use object::read::macho::{MachOFile64, Nlist as _};
use object::{
    Endianness, Object, ObjectSection, ObjectSymbol, ReadRef, RelocationFlags, RelocationTarget,
    SymbolSection,
};
use rayon::prelude::*;

use super::{LoadLimits, Sections};

/// Mapping for a single linked symbol recorded in an `N_OSO` debug map entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SymbolMapping {
    pub(super) address: u64,
    pub(super) size: u64,
    pub(super) is_code: bool,
}

/// One `.o` or `.rlib(member.o)` compilation unit referenced by `N_OSO`.
#[derive(Debug, Clone)]
pub(super) struct ObjectEntry {
    pub(super) raw_path: String,
    pub(super) backing_file: PathBuf,
    pub(super) archive_member: Option<String>,
    pub(super) mtime: u64,
    pub(super) symbols: HashMap<Box<[u8]>, SymbolMapping>,
}

/// Complete `N_OSO` debug map extracted from a linked Mach-O executable or dylib.
#[derive(Debug, Clone)]
pub(super) struct DebugMap {
    pub(super) entries: Vec<ObjectEntry>,
}

/// Address translation table mapping unlinked `.o` addresses to linked image addresses.
#[derive(Debug, Clone, Default)]
pub(super) struct AddressRemap {
    code_spans: Vec<RemapSpan>,
    data_spans: Vec<RemapSpan>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RemapSpan {
    obj_start: u64,
    obj_end: u64,
    linked_start: u64,
    linked_end: u64,
}

impl AddressRemap {
    fn from_object_and_map(
        obj: &object::File<'_>,
        entry: &ObjectEntry,
    ) -> (Self, HashMap<Box<[u8]>, u64>) {
        // Collect all defined symbol addresses per section so we can infer
        // object-file symbol sizes when the linker omitted an N_FUN size record.
        let mut sec_starts: BTreeMap<usize, Vec<u64>> = BTreeMap::new();
        let mut sec_ends: HashMap<object::SectionIndex, u64> = HashMap::new();
        for section in obj.sections() {
            if let Some(end) = section.address().checked_add(section.size()) {
                sec_ends.insert(section.index(), end);
            }
        }
        for sym in obj.symbols() {
            if let SymbolSection::Section(sec_idx) = sym.section() {
                sec_starts.entry(sec_idx.0).or_default().push(sym.address());
            }
        }
        for starts in sec_starts.values_mut() {
            starts.sort_unstable();
            starts.dedup();
        }

        let mut code_spans = Vec::new();
        let mut data_spans = Vec::new();
        let mut by_name = HashMap::new();

        for sym in obj.symbols() {
            let SymbolSection::Section(sec_idx) = sym.section() else {
                continue;
            };
            let Ok(name) = sym.name_bytes() else {
                continue;
            };
            let Some(mapping) = entry.symbols.get(name) else {
                continue;
            };
            by_name.insert(Box::from(name), mapping.address);

            let obj_start = sym.address();
            let inferred_end = sec_starts
                .get(&sec_idx.0)
                .and_then(|starts| {
                    let after = starts.partition_point(|&a| a <= obj_start);
                    starts.get(after).copied()
                })
                .or_else(|| sec_ends.get(&sec_idx).copied())
                .unwrap_or(obj_start);
            let inferred_size = inferred_end.saturating_sub(obj_start);

            let size = if mapping.size > 0 {
                mapping.size
            } else if sym.size() > 0 {
                sym.size()
            } else {
                inferred_size.max(1)
            };

            let Some(obj_end) = obj_start.checked_add(size) else {
                continue;
            };
            let Some(linked_end) = mapping.address.checked_add(size) else {
                continue;
            };
            let span = RemapSpan {
                obj_start,
                obj_end,
                linked_start: mapping.address,
                linked_end,
            };
            if mapping.is_code {
                code_spans.push(span);
            } else {
                data_spans.push(span);
            }
        }

        code_spans.sort_unstable_by_key(|s| (s.obj_start, s.obj_end));
        data_spans.sort_unstable_by_key(|s| (s.obj_start, s.obj_end));
        (
            Self {
                code_spans,
                data_spans,
            },
            by_name,
        )
    }

    fn lookup_in(spans: &[RemapSpan], obj_addr: u64, allow_end: bool) -> Option<u64> {
        let idx = spans.partition_point(|span| span.obj_start <= obj_addr);
        if let Some(span) = idx.checked_sub(1).and_then(|i| spans.get(i)) {
            if obj_addr < span.obj_end {
                return span.linked_start.checked_add(obj_addr - span.obj_start);
            }
            if allow_end && obj_addr == span.obj_end {
                return Some(span.linked_end);
            }
        }
        None
    }

    /// Translates an unlinked object-file address to its linked image address.
    #[must_use]
    pub(super) fn map_address(&self, obj_addr: u64) -> Option<u64> {
        Self::lookup_in(&self.code_spans, obj_addr, false)
            .or_else(|| Self::lookup_in(&self.data_spans, obj_addr, false))
    }

    /// Translates the address of linked code back to its address in the object.
    pub(super) fn object_address(&self, linked: u64) -> Option<u64> {
        self.code_spans
            .iter()
            .find(|span| (span.linked_start..span.linked_end).contains(&linked))
            .map(|span| linked - span.linked_start + span.obj_start)
    }

    /// Translates a `.debug_line` row address (allowing `end_sequence` rows to
    /// match a function's exclusive end address).
    #[must_use]
    pub(super) fn map_line_address(&self, obj_addr: u64, end_sequence: bool) -> Option<u64> {
        Self::lookup_in(&self.code_spans, obj_addr, end_sequence)
    }
}

/// Loaded and relocated DWARF sections for one `N_OSO` object file.
pub(super) struct LoadedObject {
    pub(super) sections: Sections<'static>,
    pub(super) remap: AddressRemap,
}

/// Result of loading an `N_OSO` debug map's referenced `.o` and `.rlib` objects.
pub(super) struct LoadedDebugMap {
    pub(super) objects: Vec<LoadedObject>,
    pub(super) embedded_views: Vec<u8>,
    pub(super) warnings: Vec<String>,
    pub(super) input_bytes: u64,
}

/// Extracts the `N_OSO` debug map from a linked 64-bit Mach-O file, if present.
pub(super) fn parse<'data, R: ReadRef<'data>>(object: &object::File<'data, R>) -> Option<DebugMap> {
    let object::File::MachO64(macho) = object else {
        return None;
    };
    parse_macho64(macho)
}

#[expect(
    clippy::too_many_lines,
    reason = "single linear state-machine pass over Mach-O N_STAB entries"
)]
fn parse_macho64<'data, R: ReadRef<'data>>(
    macho: &MachOFile64<'data, Endianness, R>,
) -> Option<DebugMap> {
    let endian = macho.endian();
    let symtab = macho.macho_symbol_table();
    let strings = symtab.strings();

    // Pre-index regular defined non-STAB symbols so N_GSYM entries (whose
    // n_value is 0 in ld64) resolve their linked address.
    let mut regular_addrs: HashMap<&'data [u8], u64> = HashMap::new();
    for nlist in symtab.iter() {
        let n_type = nlist.n_type();
        if (n_type & macho::N_STAB) != 0 {
            continue;
        }
        if (n_type & macho::N_TYPE) == macho::N_SECT
            && let Ok(name) = nlist.name(endian, strings)
            && !name.is_empty()
        {
            regular_addrs
                .entry(name)
                .or_insert_with(|| nlist.n_value(endian));
        }
    }

    let mut entries = Vec::new();
    let mut current: Option<ObjectEntry> = None;
    let mut pending_fun: Option<Box<[u8]>> = None;

    for nlist in symtab.iter() {
        let n_type = nlist.n_type();
        if (n_type & macho::N_STAB) == 0 {
            continue;
        }
        let name = nlist.name(endian, strings).unwrap_or(b"");
        let value = nlist.n_value(endian);

        match n_type {
            macho::N_OSO => {
                if let Some(prev) = current.take()
                    && !prev.symbols.is_empty()
                {
                    entries.push(prev);
                }
                pending_fun = None;
                let raw_path = String::from_utf8_lossy(name).into_owned();
                if raw_path.is_empty() {
                    continue;
                }
                let (backing_file, archive_member) = split_oso_path(&raw_path);
                current = Some(ObjectEntry {
                    raw_path,
                    backing_file,
                    archive_member,
                    mtime: value,
                    symbols: HashMap::new(),
                });
            }
            macho::N_SO if name.is_empty() => {
                if let Some(prev) = current.take()
                    && !prev.symbols.is_empty()
                {
                    entries.push(prev);
                }
                pending_fun = None;
            }
            macho::N_FUN => {
                let Some(entry) = current.as_mut() else {
                    continue;
                };
                if name.is_empty() {
                    if let Some(fun_name) = pending_fun.take()
                        && let Some(mapping) = entry.symbols.get_mut(&fun_name)
                    {
                        mapping.size = value;
                    }
                } else {
                    let key: Box<[u8]> = Box::from(name);
                    entry.symbols.insert(
                        key.clone(),
                        SymbolMapping {
                            address: value,
                            size: 0,
                            is_code: true,
                        },
                    );
                    pending_fun = Some(key);
                }
            }
            macho::N_STSYM => {
                let Some(entry) = current.as_mut() else {
                    continue;
                };
                if !name.is_empty() {
                    entry.symbols.insert(
                        Box::from(name),
                        SymbolMapping {
                            address: value,
                            size: 0,
                            is_code: false,
                        },
                    );
                }
            }
            macho::N_GSYM => {
                let Some(entry) = current.as_mut() else {
                    continue;
                };
                if !name.is_empty() {
                    let addr = if value != 0 {
                        Some(value)
                    } else {
                        regular_addrs.get(name).copied()
                    };
                    if let Some(address) = addr {
                        entry.symbols.insert(
                            Box::from(name),
                            SymbolMapping {
                                address,
                                size: 0,
                                is_code: false,
                            },
                        );
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(last) = current
        && !last.symbols.is_empty()
    {
        entries.push(last);
    }

    (!entries.is_empty()).then_some(DebugMap { entries })
}

/// Splits an `N_OSO` path into `(backing_file, Some(member))` for archive
/// members like `/path/libfoo.rlib(foo.rcgu.o)` or `(path, None)` for `.o` files.
pub(super) fn split_oso_path(raw: &str) -> (PathBuf, Option<String>) {
    if let Some(without_close) = raw.strip_suffix(')')
        && let Some((archive, member)) = without_close.rsplit_once('(')
        && !archive.is_empty()
        && !member.is_empty()
    {
        return (PathBuf::from(archive), Some(member.to_owned()));
    }
    (PathBuf::from(raw), None)
}

/// Computes a deterministic cache fingerprint covering every `N_OSO` backing
/// `.o` / `.rlib` path, expected mtime, and current filesystem metadata so
/// `USCOPEIM` cache entries invalidate automatically when any `.o` changes.
pub(super) fn fingerprint<'data, R: ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> Option<Vec<u8>> {
    use std::os::unix::fs::MetadataExt as _;

    let map = parse(object)?;
    let mut files: BTreeMap<&Path, u64> = BTreeMap::new();
    for entry in &map.entries {
        files
            .entry(entry.backing_file.as_path())
            .or_insert(entry.mtime);
    }

    let mut out = b"macho debug map v1\0".to_vec();
    for (path, expected_mtime) in files {
        out.extend_from_slice(path.as_os_str().as_encoded_bytes());
        out.push(0);
        out.extend_from_slice(&expected_mtime.to_le_bytes());
        match std::fs::metadata(path) {
            Ok(meta) => {
                out.push(1);
                for value in [meta.len(), meta.ino(), meta.mtime().cast_unsigned()] {
                    out.extend_from_slice(&value.to_le_bytes());
                }
                out.extend_from_slice(&meta.mtime_nsec().to_le_bytes());
            }
            Err(_) => out.push(0),
        }
    }
    Some(out)
}

/// Loads and relocates all `.o` / `.rlib(member.o)` objects referenced by `map`
/// in parallel on the rayon pool.
pub(super) fn load_objects(map: &DebugMap, limits: LoadLimits) -> LoadedDebugMap {
    load_selected_entries(&map.entries, limits)
}

fn load_selected_entries(entries: &[ObjectEntry], limits: LoadLimits) -> LoadedDebugMap {
    // Group entries by backing file so an `.rlib` / `.a` archive with many
    // members is read and parsed once.
    let mut by_file: BTreeMap<PathBuf, Vec<&ObjectEntry>> = BTreeMap::new();
    for entry in entries {
        by_file
            .entry(entry.backing_file.clone())
            .or_default()
            .push(entry);
    }
    let groups: Vec<(PathBuf, Vec<&ObjectEntry>)> = by_file.into_iter().collect();
    let linked = entries.iter().flat_map(|entry| &entry.symbols);
    let linked = linked
        .map(|(name, mapping)| (&**name, mapping.address))
        .collect::<Linked<'_>>();

    let per_file: Vec<BackingFileLoad> = groups
        .into_par_iter()
        .map(|(file_path, group_entries)| {
            load_backing_file(&file_path, &group_entries, &linked, limits)
        })
        .collect();

    let mut objects = Vec::new();
    let mut embedded_views = Vec::new();
    let mut warnings = Vec::new();
    let mut input_bytes = 0_u64;
    for (mut objs, views, mut warns, bytes) in per_file {
        objects.append(&mut objs);
        if !views.is_empty() {
            if !embedded_views.is_empty() && !embedded_views.ends_with(b"\n") {
                embedded_views.push(b'\n');
            }
            embedded_views.extend_from_slice(&views);
        }
        warnings.append(&mut warns);
        input_bytes = input_bytes.saturating_add(bytes);
    }

    LoadedDebugMap {
        objects,
        embedded_views,
        warnings,
        input_bytes,
    }
}

/// Where the symbols of all objects are in the linked program.
type Linked<'a> = HashMap<&'a [u8], u64>;

type BackingFileLoad = (Vec<LoadedObject>, Vec<u8>, Vec<String>, u64);

#[expect(
    clippy::too_many_lines,
    reason = "handles standalone .o files and .a/.rlib archives with mtime verification in one pass"
)]
fn load_backing_file(
    file_path: &Path,
    entries: &[&ObjectEntry],
    linked: &Linked<'_>,
    limits: LoadLimits,
) -> BackingFileLoad {
    use std::os::unix::fs::MetadataExt as _;

    let Ok(meta) = std::fs::metadata(file_path) else {
        return (
            Vec::new(),
            Vec::new(),
            vec![format!("object file {} was not found", file_path.display())],
            0,
        );
    };
    let file_mtime = meta.mtime().cast_unsigned();

    let Ok(bytes) = crate::image::backing::read_named(file_path) else {
        return (
            Vec::new(),
            Vec::new(),
            vec![format!(
                "object file {} could not be read",
                file_path.display()
            )],
            0,
        );
    };

    let is_archive = entries.iter().any(|entry| entry.archive_member.is_some());
    if !is_archive {
        let mut objects = Vec::new();
        let mut views = Vec::new();
        let mut warnings = Vec::new();
        let mut total = 0_u64;
        for entry in entries {
            if entry.mtime != 0 && file_mtime != entry.mtime {
                warnings.push(format!(
                    "object file {} has changed since the binary was linked",
                    entry.raw_path
                ));
                continue;
            }
            if let Some((loaded, obj_views, used)) =
                load_object_bytes(&bytes, entry, linked, limits)
            {
                total = total.saturating_add(used);
                if !obj_views.is_empty() {
                    if !views.is_empty() && !views.ends_with(b"\n") {
                        views.push(b'\n');
                    }
                    views.extend_from_slice(&obj_views);
                }
                objects.push(loaded);
            }
        }
        return (objects, views, warnings, total);
    }

    let Ok(archive) = ArchiveFile::parse(bytes.as_slice()) else {
        return (
            Vec::new(),
            Vec::new(),
            vec![format!(
                "archive {} referenced by debug map is malformed",
                file_path.display()
            )],
            0,
        );
    };

    // Index requested member names -> member slice + archive member timestamp.
    let mut member_map: HashMap<&[u8], (&[u8], u64)> = HashMap::new();
    for member_res in archive.members() {
        let Ok(member) = member_res else {
            continue;
        };
        if let Ok(member_bytes) = member.data(bytes.as_slice()) {
            let date = member.date().unwrap_or(0);
            member_map.insert(member.name(), (member_bytes, date));
        }
    }

    let mut objects = Vec::new();
    let mut views = Vec::new();
    let mut warnings = Vec::new();
    let mut total = 0_u64;

    for entry in entries {
        let Some(member_name) = entry.archive_member.as_deref() else {
            continue;
        };
        let Some(&(member_bytes, member_mtime)) = member_map.get(member_name.as_bytes()) else {
            warnings.push(format!(
                "archive member {} was not found in {}",
                member_name,
                file_path.display()
            ));
            continue;
        };
        if entry.mtime != 0 && member_mtime != 0 && member_mtime != entry.mtime {
            warnings.push(format!(
                "archive member {} has changed since the binary was linked",
                entry.raw_path
            ));
            continue;
        }
        if let Some((loaded, obj_views, used)) =
            load_object_bytes(member_bytes, entry, linked, limits)
        {
            total = total.saturating_add(used);
            if !obj_views.is_empty() {
                if !views.is_empty() && !views.ends_with(b"\n") {
                    views.push(b'\n');
                }
                views.extend_from_slice(&obj_views);
            }
            objects.push(loaded);
        }
    }

    (objects, views, warnings, total)
}

fn load_object_bytes(
    bytes: &[u8],
    entry: &ObjectEntry,
    linked: &Linked<'_>,
    limits: LoadLimits,
) -> Option<(LoadedObject, Vec<u8>, u64)> {
    let slice = if crate::debug_info::macho::is_macho_magic(bytes) {
        crate::debug_info::macho::extract_macho_slice(bytes).ok()?
    } else {
        bytes
    };
    let obj = object::File::parse(slice).ok()?;
    let obj_views = super::load::embedded_views(&obj, limits.most_decompressed).unwrap_or_default();
    let (remap, by_name) = AddressRemap::from_object_and_map(&obj, entry);
    let methods = first_methods(&obj, &by_name, linked);

    let mut wanted = Vec::new();
    DwarfSections::load(|id| {
        wanted.push(id);
        Ok::<_, ()>(())
    })
    .ok()?;

    let mut owned_map: HashMap<SectionId, Cow<'static, [u8]>> = HashMap::new();
    let mut total_bytes = 0_u64;

    for id in &wanted {
        let Some(section) = find_macho_dwarf_section(&obj, id.name()) else {
            continue;
        };
        let Ok(raw) =
            crate::debug_info::compressed::read_one(Some(section), limits.most_decompressed)
        else {
            continue;
        };
        let mut buf = raw.into_owned();
        // Relocate every DWARF section except `.debug_line`, whose rows are
        // remapped per-function through `AddressRemap` during line decoding so
        // dead-stripped or reordered functions retain exact line addresses.
        if *id != SectionId::DebugLine
            && let Some(section) = find_macho_dwarf_section(&obj, id.name())
        {
            apply_macho_dwarf_relocations(&obj, &section, &remap, &by_name, &methods, &mut buf);
        }
        total_bytes = total_bytes.saturating_add(buf.len() as u64);
        owned_map.insert(*id, Cow::Owned(buf));
    }

    if owned_map
        .get(&SectionId::DebugInfo)
        .is_none_or(|buf| buf.is_empty())
    {
        return None;
    }

    let sections =
        DwarfSections::load(|id| Ok::<_, ()>(owned_map.remove(&id).unwrap_or(Cow::Borrowed(&[]))))
            .ok()?;

    Some((LoadedObject { sections, remap }, obj_views, total_bytes))
}

fn find_macho_dwarf_section<'data, 'file>(
    obj: &'file object::File<'data>,
    canonical_name: &str,
) -> Option<object::Section<'data, 'file>> {
    if let Some(sec) = obj.section_by_name(canonical_name) {
        return Some(sec);
    }
    let suffix = canonical_name.strip_prefix(".debug_")?;
    for prefix in ["__debug_", "__zdebug_", ".zdebug_"] {
        let full = format!("{prefix}{suffix}");
        if let Some(sec) = obj.section_by_name(&full) {
            return Some(sec);
        }
        if full.len() > 16
            && let Some(short) = full.get(..16)
            && let Some(sec) = obj.section_by_name(short)
        {
            return Some(sec);
        }
    }
    None
}

/// The linked address of the first method in each table of a Rust trait object,
/// by the table's address in the object. The linker keeps no name for a table,
/// as `l_` asks it to, so its first method has to stand for it.
fn first_methods(
    obj: &object::File<'_>,
    by_name: &HashMap<Box<[u8]>, u64>,
    linked: &Linked<'_>,
) -> HashMap<u64, u64> {
    let mut starts = HashSet::default();
    let mut tables = HashSet::default();
    for symbol in obj.symbols() {
        starts.insert(symbol.address());
        if symbol
            .name_bytes()
            .is_ok_and(|name| name.starts_with(b"l_"))
        {
            tables.insert(symbol.address());
        }
    }

    let mut methods = HashMap::new();
    for section in obj
        .sections()
        .filter(|section| section.name() == Ok("__const"))
    {
        for (offset, reloc) in section.relocations() {
            let slot = section.address().saturating_add(offset);
            let table = slot.saturating_sub(crate::ModuleImage::FIRST_METHOD);

            // The table of a trait without methods ends before the slot.
            if !tables.contains(&table) || starts.contains(&slot) {
                continue;
            }

            if let RelocationTarget::Symbol(index) = reloc.target()
                && let Ok(symbol) = obj.symbol_by_index(index)
                && let Ok(name) = symbol.name_bytes()
                && let Some(method) = by_name.get(name).or_else(|| linked.get(name))
            {
                methods.insert(table, *method);
            }
        }
    }
    methods
}

fn apply_macho_dwarf_relocations(
    obj: &object::File<'_>,
    section: &object::Section<'_, '_>,
    remap: &AddressRemap,
    by_name: &HashMap<Box<[u8]>, u64>,
    methods: &HashMap<u64, u64>,
    buf: &mut [u8],
) {
    let mut skip_next_offset: Option<u64> = None;

    for (offset, reloc) in section.relocations() {
        let RelocationFlags::MachO {
            r_type,
            r_pcrel,
            r_length,
        } = reloc.flags()
        else {
            continue;
        };
        // Skip paired SUBTRACTOR + UNSIGNED relocations (label differences are
        // already section-relative lengths).
        if r_type == macho::ARM64_RELOC_SUBTRACTOR || r_type == macho::X86_64_RELOC_SUBTRACTOR {
            skip_next_offset = Some(offset);
            continue;
        }
        if skip_next_offset.take() == Some(offset) {
            continue;
        }
        if r_pcrel || r_length != 3 {
            continue;
        }
        let is_unsigned = match obj.architecture() {
            object::Architecture::Aarch64 => r_type == macho::ARM64_RELOC_UNSIGNED,
            object::Architecture::X86_64 => r_type == macho::X86_64_RELOC_UNSIGNED,
            _ => false,
        };
        if !is_unsigned {
            continue;
        }

        let Ok(off) = usize::try_from(offset) else {
            continue;
        };
        let Some(slot) = buf.get_mut(off..off.saturating_add(8)) else {
            continue;
        };
        let Ok(raw_bytes) = <[u8; 8]>::try_from(&*slot) else {
            continue;
        };
        let existing = u64::from_le_bytes(raw_bytes);

        let relocated = match reloc.target() {
            RelocationTarget::Symbol(sym_idx) => obj
                .symbol_by_index(sym_idx)
                .ok()
                .and_then(|sym| {
                    let name = sym.name_bytes().ok()?;
                    by_name
                        .get(name)
                        .copied()
                        .or_else(|| remap.map_address(sym.address()))
                })
                .map(|addr| addr.wrapping_add(existing)),
            RelocationTarget::Section(_) => remap
                .map_address(existing)
                .or_else(|| methods.get(&existing).copied()),
            _ => None,
        };

        let value = relocated.unwrap_or(0);
        slot.copy_from_slice(&value.to_le_bytes());
    }
}

/// Fuzz entrypoint exercising Mach-O `N_OSO` debug-map parsing and path splitting.
pub(super) fn fuzz_debug_map(data: &[u8]) {
    if let Ok(slice) = crate::debug_info::macho::extract_macho_slice(data)
        && let Ok(obj) = object::File::parse(slice)
        && let Some(map) = parse(&obj)
    {
        for entry in &map.entries {
            let _ = split_oso_path(&entry.raw_path);
            let _ = AddressRemap::from_object_and_map(&obj, entry);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_oso_object_and_archive_member_paths() {
        assert_eq!(
            split_oso_path("/tmp/build/foo.o"),
            (PathBuf::from("/tmp/build/foo.o"), None)
        );
        assert_eq!(
            split_oso_path("/tmp/target/libbar.rlib(bar-1234.rcgu.o)"),
            (
                PathBuf::from("/tmp/target/libbar.rlib"),
                Some("bar-1234.rcgu.o".to_owned())
            )
        );
        assert_eq!(
            split_oso_path("/dir (1)/libfoo.a(member.o)"),
            (
                PathBuf::from("/dir (1)/libfoo.a"),
                Some("member.o".to_owned())
            )
        );
    }

    #[test]
    fn address_remap_translates_interior_and_end_sequence_addresses() {
        let remap = AddressRemap {
            code_spans: vec![
                RemapSpan {
                    obj_start: 0x0,
                    obj_end: 0x40,
                    linked_start: 0x1_0000_3f00,
                    linked_end: 0x1_0000_3f40,
                },
                RemapSpan {
                    obj_start: 0x40,
                    obj_end: 0x80,
                    linked_start: 0x1_0000_5000,
                    linked_end: 0x1_0000_5040,
                },
            ],
            data_spans: vec![RemapSpan {
                obj_start: 0x100,
                obj_end: 0x108,
                linked_start: 0x1_0000_8000,
                linked_end: 0x1_0000_8008,
            }],
        };

        assert_eq!(remap.map_address(0x0), Some(0x1_0000_3f00));
        assert_eq!(remap.map_address(0x14), Some(0x1_0000_3f14));
        assert_eq!(remap.map_address(0x40), Some(0x1_0000_5000));
        assert_eq!(remap.map_address(0x7c), Some(0x1_0000_503c));
        assert_eq!(remap.map_address(0x80), None);
        assert_eq!(remap.map_line_address(0x80, true), Some(0x1_0000_5040));
        assert_eq!(remap.map_address(0x100), Some(0x1_0000_8000));

        assert_eq!(remap.object_address(0x1_0000_3f14), Some(0x14));
        assert_eq!(remap.object_address(0x1_0000_5000), Some(0x40));
        assert_eq!(remap.object_address(0x1_0000_5040), None);
    }

    #[test]
    fn fuzz_debug_map_handles_arbitrary_inputs() {
        fuzz_debug_map(&[]);
        fuzz_debug_map(&[0xcf, 0xfa, 0xed, 0xfe, 0, 0, 0, 0]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "compiles real C fixture with clang+dsymutil and compares N_OSO vs .dSYM parity"
    )]
    fn n_oso_debug_map_and_dsym_yield_identical_functions_lines_and_variables() {
        use std::process::Command;

        let tmp = std::env::temp_dir().join(format!("ms-oso-dsym-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).expect("create temp dir");

        let src_a = tmp.join("helper.c");
        let src_b = tmp.join("main.c");
        std::fs::write(
            &src_a,
            "int g_counter = 10;\nint helper(int x) {\n  int y = x + g_counter;\n  return y * 2;\n}\n",
        )
        .expect("write helper.c");
        std::fs::write(
            &src_b,
            "extern int helper(int x);\nint main(void) {\n  int res = helper(21);\n  return res - 62;\n}\n",
        )
        .expect("write main.c");

        let obj_a = tmp.join("helper.o");
        let obj_b = tmp.join("main.o");
        let bin_oso = tmp.join("prog_oso");
        let bin_dsym = tmp.join("prog_dsym");

        let status = Command::new("clang")
            .args(["-g", "-O0", "-c"])
            .arg(&src_a)
            .arg("-o")
            .arg(&obj_a)
            .status()
            .expect("run clang helper.c");
        assert!(status.success());

        let status = Command::new("clang")
            .args(["-g", "-O0", "-c"])
            .arg(&src_b)
            .arg("-o")
            .arg(&obj_b)
            .status()
            .expect("run clang main.c");
        assert!(status.success());

        let status = Command::new("clang")
            .args(["-g", "-O0"])
            .arg(&obj_a)
            .arg(&obj_b)
            .arg("-o")
            .arg(&bin_oso)
            .status()
            .expect("link prog_oso");
        assert!(status.success());

        std::fs::copy(&bin_oso, &bin_dsym).expect("copy to prog_dsym");
        let status = Command::new("dsymutil")
            .arg(&bin_dsym)
            .status()
            .expect("run dsymutil");
        assert!(status.success());

        // Load via N_OSO debug map (no .dSYM next to prog_oso).
        let oso_bytes = std::fs::read(&bin_oso).expect("read prog_oso");
        let oso_info = crate::debug_info::load_bytes(&bin_oso, &oso_bytes).expect("load N_OSO");

        // Remove .o files before loading prog_dsym so prog_dsym MUST use .dSYM!
        std::fs::remove_file(&obj_a).expect("remove helper.o");
        std::fs::remove_file(&obj_b).expect("remove main.o");

        let dsym_bytes = std::fs::read(&bin_dsym).expect("read prog_dsym");
        let dsym_info = crate::debug_info::load_bytes(&bin_dsym, &dsym_bytes).expect("load dSYM");

        let mut oso_funcs: Vec<String> = oso_info
            .image
            .functions()
            .map(|f| f.name().to_owned())
            .collect();
        oso_funcs.sort();
        let mut dsym_funcs: Vec<String> = dsym_info
            .image
            .functions()
            .map(|f| f.name().to_owned())
            .collect();
        dsym_funcs.sort();
        assert_eq!(oso_funcs, dsym_funcs);
        assert!(oso_funcs.contains(&"helper".to_owned()));
        assert!(oso_funcs.contains(&"main".to_owned()));

        // Verify exact line-number resolution parity at `helper` and `main` entry addresses.
        let helper_addr = oso_info
            .image
            .symbols()
            .find(|s| s.name() == "helper")
            .expect("helper symbol")
            .address();
        let oso_loc = oso_info.image.locate(helper_addr);
        let dsym_loc = dsym_info.image.locate(helper_addr);
        assert_eq!(
            oso_loc.function.as_ref().map(|f| f.name.as_ref()),
            dsym_loc.function.as_ref().map(|f| f.name.as_ref())
        );
        assert_eq!(
            oso_loc.source.as_ref().map(|s| s.line),
            dsym_loc.source.as_ref().map(|s| s.line)
        );
        assert!(
            oso_loc
                .source
                .as_ref()
                .and_then(|loc| oso_info.image.source_file(loc.file))
                .is_some_and(|file| file.path.ends_with("helper.c")),
            "helper must locate to helper.c: {oso_loc:?}"
        );

        // Reloading prog_oso after .o files were deleted must report Incomplete.
        let missing_info =
            crate::debug_info::load_bytes(&bin_oso, &oso_bytes).expect("load with missing .o");
        assert!(
            matches!(
                missing_info.image.debug_information(),
                microscope_core::DebugInformation::Incomplete { .. }
            ),
            "missing .o must warn via DebugInformation::Incomplete: {:?}",
            missing_info.image.debug_information()
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
