//! Safe Mach-O thin/fat slice extraction, streaming `LC_UUID` reading, and
//! Mach-O section/symbol helpers under `ParseBudget`.

use std::io::{self, SeekFrom};

use object::macho;
use object::read::macho::{FatArch as _, MachOFatFile32, MachOFatFile64};
use object::{
    Architecture, Endian as _, Endianness, Object as _, ObjectSection as _, ObjectSegment as _,
    ReadRef, SectionFlags,
};

use super::{BuildId, SymbolError};

const MAX_FAT_ARCHES: usize = 32;
const MAX_LOAD_COMMANDS: usize = 4096;
const MAX_LOAD_COMMANDS_BYTES: usize = 256 * 1024;

/// Error returned when extracting an `arm64` slice from a Mach-O or universal binary.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MachoSliceError {
    #[error("not a Mach-O or universal binary")]
    NotMachO,

    #[error("malformed universal Mach-O header: {0}")]
    MalformedFat(String),

    #[error("universal Mach-O binary does not contain an arm64 slice")]
    NoArm64Slice,

    #[error("universal Mach-O slice lies outside the file bounds")]
    SliceOutOfBounds,
}

/// Sub-range adapter implementing [`object::ReadRef`] over a slice `(offset, len)`
/// of an underlying `ReadRef` so fat Mach-O files parse without full-file copies.
#[derive(Debug, Clone, Copy)]
pub struct SliceRef<R> {
    inner: R,
    offset: u64,
    len: u64,
}

impl<R> SliceRef<R> {
    #[must_use]
    pub const fn new(inner: R, offset: u64, len: u64) -> Self {
        Self { inner, offset, len }
    }
}

impl<'data, R: ReadRef<'data>> ReadRef<'data> for SliceRef<R> {
    fn len(self) -> Result<u64, ()> {
        Ok(self.len)
    }

    fn read_bytes_at(self, offset: u64, size: u64) -> Result<&'data [u8], ()> {
        let end = offset.checked_add(size).ok_or(())?;
        if end > self.len {
            return Err(());
        }
        let base = self.offset.checked_add(offset).ok_or(())?;
        self.inner.read_bytes_at(base, size)
    }

    fn read_bytes_at_until(
        self,
        range: std::ops::Range<u64>,
        delimiter: u8,
    ) -> Result<&'data [u8], ()> {
        if range.start > range.end {
            return Err(());
        }
        if range.end > self.len {
            return Err(());
        }
        let start = self.offset.checked_add(range.start).ok_or(())?;
        let end = self.offset.checked_add(range.end).ok_or(())?;
        self.inner.read_bytes_at_until(start..end, delimiter)
    }
}

/// Returns `true` if `head` starts with a thin or fat Mach-O magic number.
#[must_use]
pub fn is_macho_magic(head: &[u8]) -> bool {
    let Some(magic_bytes) = head.get(..4).and_then(|s| <[u8; 4]>::try_from(s).ok()) else {
        return false;
    };
    let be = u32::from_be_bytes(magic_bytes);
    matches!(
        be,
        macho::MH_MAGIC
            | macho::MH_CIGAM
            | macho::MH_MAGIC_64
            | macho::MH_CIGAM_64
            | macho::FAT_MAGIC
            | macho::FAT_CIGAM
            | macho::FAT_MAGIC_64
            | macho::FAT_CIGAM_64
    )
}

/// Extracts the thin Mach-O byte slice from either a thin Mach-O or a universal
/// (fat32/fat64) Mach-O binary, selecting the `arm64` slice when universal.
pub fn extract_macho_slice(bytes: &[u8]) -> Result<&[u8], MachoSliceError> {
    let (offset, size) = extract_macho_slice_range(bytes, bytes.len() as u64)?;
    let start = usize::try_from(offset).map_err(|_| MachoSliceError::SliceOutOfBounds)?;
    let end = offset
        .checked_add(size)
        .and_then(|end| usize::try_from(end).ok())
        .ok_or(MachoSliceError::SliceOutOfBounds)?;
    bytes
        .get(start..end)
        .ok_or(MachoSliceError::SliceOutOfBounds)
}

/// Parses an ELF, thin Mach-O, or universal (fat32/fat64) Mach-O binary from
/// `bytes`, automatically unwrapping the `arm64` slice when given a universal
/// Mach-O archive.
pub fn parse_native_object(bytes: &[u8]) -> Result<object::File<'_>, String> {
    let slice = if is_macho_magic(bytes) {
        extract_macho_slice(bytes).map_err(|e| e.to_string())?
    } else {
        bytes
    };
    object::File::parse(slice).map_err(|e| e.to_string())
}

/// Parses an ELF, thin Mach-O, or universal Mach-O binary from any [`ReadRef`].
///
/// Unwraps the target `arm64` slice via [`SliceRef`] without reading the entire
/// file into memory.
pub fn parse_native_read_ref<'data, R: ReadRef<'data>>(
    data: R,
) -> Result<object::File<'data, SliceRef<R>>, String> {
    let len = data
        .len()
        .map_err(|()| "failed to read object length".to_owned())?;
    let head = data.read_bytes_at(0, len.min(4)).unwrap_or(&[]);
    let (offset, size) = if is_macho_magic(head) {
        extract_macho_slice_range(data, len).map_err(|e| e.to_string())?
    } else {
        (0, len)
    };
    object::File::parse(SliceRef::new(data, offset, size)).map_err(|e| e.to_string())
}

/// Computes `(offset, size)` for a thin or universal Mach-O slice over any [`ReadRef`].
pub fn extract_macho_slice_range<'data, R: ReadRef<'data>>(
    data: R,
    length: u64,
) -> Result<(u64, u64), MachoSliceError> {
    let head = data
        .read_bytes_at(0, length.min(4))
        .map_err(|()| MachoSliceError::NotMachO)?;
    let magic_bytes = head
        .get(..4)
        .and_then(|s| <[u8; 4]>::try_from(s).ok())
        .ok_or(MachoSliceError::NotMachO)?;
    let be = u32::from_be_bytes(magic_bytes);

    match be {
        macho::MH_MAGIC | macho::MH_CIGAM | macho::MH_MAGIC_64 | macho::MH_CIGAM_64 => {
            Ok((0, length))
        }
        macho::FAT_MAGIC | macho::FAT_CIGAM => {
            let fat = MachOFatFile32::parse(data)
                .map_err(|error| MachoSliceError::MalformedFat(error.to_string()))?;
            let arches = fat.arches();
            if arches.len() > MAX_FAT_ARCHES {
                return Err(MachoSliceError::MalformedFat(
                    "fat32 arch count exceeds limit".to_owned(),
                ));
            }
            select_fat_arm64(arches, length)
        }
        macho::FAT_MAGIC_64 | macho::FAT_CIGAM_64 => {
            let fat = MachOFatFile64::parse(data)
                .map_err(|error| MachoSliceError::MalformedFat(error.to_string()))?;
            let arches = fat.arches();
            if arches.len() > MAX_FAT_ARCHES {
                return Err(MachoSliceError::MalformedFat(
                    "fat64 arch count exceeds limit".to_owned(),
                ));
            }
            select_fat_arm64(arches, length)
        }
        _ => Err(MachoSliceError::NotMachO),
    }
}

fn select_fat_arm64<A: object::read::macho::FatArch>(
    arches: &[A],
    total_len: u64,
) -> Result<(u64, u64), MachoSliceError> {
    // Prefer standard ARM64_ALL, then ARM64E, then any Aarch64 slice.
    let best = arches
        .iter()
        .filter(|arch| arch.architecture() == Architecture::Aarch64)
        .min_by_key(|arch| {
            let subtype = arch.cpusubtype() & !macho::CPU_SUBTYPE_MASK;
            match subtype {
                macho::CPU_SUBTYPE_ARM64_ALL => 0_u8,
                macho::CPU_SUBTYPE_ARM64E => 1,
                _ => 2,
            }
        })
        .ok_or(MachoSliceError::NoArm64Slice)?;

    let offset = best.offset().into();
    let size = best.size().into();
    let end = offset
        .checked_add(size)
        .ok_or(MachoSliceError::SliceOutOfBounds)?;
    if end > total_len {
        return Err(MachoSliceError::SliceOutOfBounds);
    }
    Ok((offset, size))
}

/// Extracts a single thin object slice from `bytes`.
///
/// For fat/universal Mach-O archives (`FAT_MAGIC` / `FAT_MAGIC_64`), prefers
/// the `arm64` slice, falling back to `x86_64`, then the first slice. For
/// non-fat inputs (thin Mach-O or ELF), returns `bytes` unchanged.
pub fn extract_object_slice(bytes: &[u8]) -> Result<&[u8], SymbolError> {
    let Some(magic_bytes) = bytes.get(..4).and_then(|s| <[u8; 4]>::try_from(s).ok()) else {
        return Ok(bytes);
    };
    let magic_be = u32::from_be_bytes(magic_bytes);
    match magic_be {
        macho::FAT_MAGIC | macho::FAT_CIGAM => {
            let fat = MachOFatFile32::parse(bytes)
                .map_err(|e| SymbolError::NotElf(format!("invalid fat32 Mach-O: {e}")))?;
            let arches = fat.arches();
            if arches.is_empty() || arches.len() > MAX_FAT_ARCHES {
                return Err(SymbolError::NotElf("invalid fat32 arch count".to_owned()));
            }
            let chosen = pick_fat_arch(arches)?;
            chosen
                .data(bytes)
                .map_err(|e| SymbolError::NotElf(format!("invalid fat32 slice: {e}")))
        }
        macho::FAT_MAGIC_64 | macho::FAT_CIGAM_64 => {
            let fat = MachOFatFile64::parse(bytes)
                .map_err(|e| SymbolError::NotElf(format!("invalid fat64 Mach-O: {e}")))?;
            let arches = fat.arches();
            if arches.is_empty() || arches.len() > MAX_FAT_ARCHES {
                return Err(SymbolError::NotElf("invalid fat64 arch count".to_owned()));
            }
            let chosen = pick_fat_arch(arches)?;
            chosen
                .data(bytes)
                .map_err(|e| SymbolError::NotElf(format!("invalid fat64 slice: {e}")))
        }
        _ => Ok(bytes),
    }
}

const fn fat_arch_rank(cputype: u32, cpusubtype: u32) -> u8 {
    let subtype = cpusubtype & !macho::CPU_SUBTYPE_MASK;
    match cputype {
        macho::CPU_TYPE_ARM64 => match subtype {
            macho::CPU_SUBTYPE_ARM64_ALL => 0,
            macho::CPU_SUBTYPE_ARM64E => 1,
            _ => 2,
        },
        macho::CPU_TYPE_X86_64 => 3,
        _ => 4,
    }
}

fn pick_fat_arch<A: object::read::macho::FatArch>(arches: &[A]) -> Result<&A, SymbolError> {
    arches
        .iter()
        .enumerate()
        .min_by_key(|&(idx, a)| (fat_arch_rank(a.cputype(), a.cpusubtype()), idx))
        .map(|(_, a)| a)
        .ok_or_else(|| SymbolError::NotElf("empty fat Mach-O archive".to_owned()))
}

#[must_use]
pub const fn is_supported_object(file: &object::File<'_>) -> bool {
    matches!(
        file,
        object::File::Elf32(_)
            | object::File::Elf64(_)
            | object::File::MachO32(_)
            | object::File::MachO64(_)
    )
}

#[must_use]
pub const fn is_macho(file: &object::File<'_>) -> bool {
    matches!(file, object::File::MachO32(_) | object::File::MachO64(_))
}

/// Returns the ELF GNU build-ID or, for Mach-O images, the 16-byte `LC_UUID`.
#[must_use]
pub fn object_build_id<'data, R: ReadRef<'data>>(file: &object::File<'data, R>) -> Option<Vec<u8>> {
    if let Ok(Some(id)) = file.build_id()
        && !id.is_empty()
    {
        return Some(id.to_vec());
    }
    file.mach_uuid().ok().flatten().map(|uuid| uuid.to_vec())
}

pub fn extract_build_id_from_file(file: &object::File<'_>) -> Result<BuildId, SymbolError> {
    if let Some(raw) = file
        .build_id()
        .map_err(|e| SymbolError::NotElf(e.to_string()))?
    {
        return BuildId::from_bytes(raw);
    }
    if let Some(uuid) = file
        .mach_uuid()
        .map_err(|e| SymbolError::NotElf(e.to_string()))?
    {
        return BuildId::from_bytes(&uuid);
    }
    Err(SymbolError::MissingBuildId)
}

#[must_use]
pub fn has_dwarf_in_file(file: &object::File<'_>) -> bool {
    file.section_by_name(".debug_info")
        .or_else(|| file.section_by_name(".zdebug_info"))
        .or_else(|| file.section_by_name("__debug_info"))
        .or_else(|| file.section_by_name("__zdebug_info"))
        .is_some_and(|s| s.size() > 0)
}

/// Returns `true` if `bytes` is a Mach-O binary with no embedded DWARF sections
/// whose symbol table contains `N_OSO` (`0x66`) debug-map object references.
#[must_use]
pub fn has_unpacked_debug_map(bytes: &[u8]) -> bool {
    use object::macho::N_OSO;
    use object::read::macho::{MachOFile64, Nlist as _};

    let Ok(slice) = extract_object_slice(bytes) else {
        return false;
    };
    let Ok(file) = object::File::parse(slice) else {
        return false;
    };
    if !is_macho(&file) || has_dwarf_in_file(&file) {
        return false;
    }
    let Ok(macho64) = MachOFile64::<Endianness>::parse(slice) else {
        return false;
    };
    let endian = macho64.endian();
    let table = macho64.macho_symbol_table();
    (0..table.len()).any(|idx| {
        table
            .symbol(object::SymbolIndex(idx))
            .is_ok_and(|sym| sym.n_type() == N_OSO && sym.n_strx(endian) != 0)
    })
}

/// Returns `true` if a Mach-O section's flags mark it as containing instructions.
#[must_use]
pub const fn is_code_section_flags(flags: u32) -> bool {
    (flags & (macho::S_ATTR_PURE_INSTRUCTIONS | macho::S_ATTR_SOME_INSTRUCTIONS)) != 0
}

#[must_use]
pub const fn is_macho_executable_section(flags: SectionFlags) -> bool {
    matches!(
        flags,
        SectionFlags::MachO { flags } if is_code_section_flags(flags)
    )
}

/// Returns `true` if `section` belongs to a writable Mach-O segment (`VM_PROT_WRITE`).
#[must_use]
pub fn is_section_writable<'data, R: ReadRef<'data>>(
    object: &object::File<'data, R>,
    section: &object::Section<'data, '_, R>,
) -> bool {
    let seg_name = section.segment_name_bytes().ok().flatten();
    if let Some(seg_name) = seg_name {
        for segment in object.segments() {
            if segment.name_bytes().ok().flatten() == Some(seg_name)
                && let object::SegmentFlags::MachO { initprot, .. } = segment.flags()
            {
                return (initprot & macho::VM_PROT_WRITE) != 0;
            }
        }
    }
    matches!(
        section.kind(),
        object::SectionKind::Data
            | object::SectionKind::UninitializedData
            | object::SectionKind::Common
    )
}

/// Returns `true` if a Mach-O segment is `__PAGEZERO` (zero protection, unmapped guard).
#[must_use]
pub fn is_pagezero_segment<'data, S: object::ObjectSegment<'data>>(segment: &S) -> bool {
    if segment.name_bytes().ok().flatten() == Some(b"__PAGEZERO") {
        return true;
    }
    matches!(
        segment.flags(),
        object::SegmentFlags::MachO {
            initprot: 0,
            maxprot: 0,
            ..
        }
    )
}

/// Strips Mach-O's single leading `'_'` C-ABI symbol prefix so symbol names
/// match ELF conventions for demangling and runtime lookups.
#[must_use]
pub fn strip_leading_underscore(name: &[u8]) -> &[u8] {
    name.strip_prefix(b"_")
        .filter(|rest| !rest.is_empty())
        .unwrap_or(name)
}

/// String variant of [`strip_leading_underscore`].
#[must_use]
pub fn strip_leading_underscore_str(name: &str) -> &str {
    name.strip_prefix('_')
        .filter(|rest| !rest.is_empty())
        .unwrap_or(name)
}

/// Looks up a DWARF section by its canonical `.debug_*` name across ELF and Mach-O.
///
/// Handles `.debug_*`, `.zdebug_*`, `__debug_*`, `__zdebug_*`, and 16-byte
/// truncated Mach-O section names such as `__debug_str_offs`.
#[must_use]
pub fn find_section<'data, 'file>(
    file: &'file object::File<'data>,
    name: &str,
) -> Option<object::Section<'data, 'file>> {
    if let Some(sec) = file.section_by_name(name) {
        return Some(sec);
    }
    let rest = name.strip_prefix(".debug_")?;
    if let Some(sec) = file.section_by_name(&format!(".zdebug_{rest}")) {
        return Some(sec);
    }
    let macho_full = format!("__debug_{rest}");
    if let Some(sec) = file.section_by_name(&macho_full) {
        return Some(sec);
    }
    if macho_full.len() > 16
        && let Some(short) = macho_full.get(..16)
        && let Some(sec) = file.section_by_name(short)
    {
        return Some(sec);
    }
    let macho_z = format!("__zdebug_{rest}");
    if let Some(sec) = file.section_by_name(&macho_z) {
        return Some(sec);
    }
    if macho_z.len() > 16
        && let Some(short) = macho_z.get(..16)
    {
        return file.section_by_name(short);
    }
    None
}

/// Streams Mach-O headers and load commands from `reader` to extract `LC_UUID`.
///
/// Supports thin 32/64-bit Mach-O (little/big endian) and fat32/fat64
/// universal Mach-O (preferring `arm64`) without reading the full file.
pub fn read_macho_uuid_from_reader<R: io::Read + io::Seek>(
    reader: &mut R,
) -> io::Result<Option<BuildId>> {
    reader.seek(SeekFrom::Start(0))?;
    let mut head = [0_u8; 8];
    let n = super::read_prefix(reader, &mut head)?;
    if n < 8 {
        return Ok(None);
    }
    let magic_be = u32::from_be_bytes([head[0], head[1], head[2], head[3]]);
    match magic_be {
        macho::FAT_MAGIC => {
            let count = u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize;
            if count == 0 || count > MAX_FAT_ARCHES {
                return Ok(None);
            }
            let mut entries = vec![0_u8; count * 20];
            if reader.read_exact(&mut entries).is_err() {
                return Ok(None);
            }
            let Some(offset) = pick_fat32_offset(&entries) else {
                return Ok(None);
            };
            read_thin_macho_uuid(reader, offset)
        }
        macho::FAT_MAGIC_64 => {
            let count = u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize;
            if count == 0 || count > MAX_FAT_ARCHES {
                return Ok(None);
            }
            let mut entries = vec![0_u8; count * 32];
            if reader.read_exact(&mut entries).is_err() {
                return Ok(None);
            }
            let Some(offset) = pick_fat64_offset(&entries) else {
                return Ok(None);
            };
            read_thin_macho_uuid(reader, offset)
        }
        macho::MH_MAGIC | macho::MH_CIGAM | macho::MH_MAGIC_64 | macho::MH_CIGAM_64 => {
            read_thin_macho_uuid(reader, 0)
        }
        _ => Ok(None),
    }
}

fn pick_fat32_offset(entries: &[u8]) -> Option<u64> {
    entries
        .as_chunks::<20>()
        .0
        .iter()
        .enumerate()
        .min_by_key(|&(idx, chunk)| {
            let cputype = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let cpusubtype = u32::from_be_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
            (fat_arch_rank(cputype, cpusubtype), idx)
        })
        .map(|(_, chunk)| {
            u64::from(u32::from_be_bytes([
                chunk[8], chunk[9], chunk[10], chunk[11],
            ]))
        })
}

fn pick_fat64_offset(entries: &[u8]) -> Option<u64> {
    entries
        .as_chunks::<32>()
        .0
        .iter()
        .enumerate()
        .min_by_key(|&(idx, chunk)| {
            let cputype = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            let cpusubtype = u32::from_be_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
            (fat_arch_rank(cputype, cpusubtype), idx)
        })
        .map(|(_, chunk)| {
            u64::from_be_bytes([
                chunk[8], chunk[9], chunk[10], chunk[11], chunk[12], chunk[13], chunk[14],
                chunk[15],
            ])
        })
}

fn read_thin_macho_uuid<R: io::Read + io::Seek>(
    reader: &mut R,
    base_offset: u64,
) -> io::Result<Option<BuildId>> {
    let mut hdr = [0_u8; 32];
    reader.seek(SeekFrom::Start(base_offset))?;
    let n = super::read_prefix(reader, &mut hdr)?;
    if n < 28 {
        return Ok(None);
    }
    let magic_be = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let (endian, header_size) = match magic_be {
        macho::MH_MAGIC => (Endianness::Big, 28_u64),
        macho::MH_CIGAM => (Endianness::Little, 28_u64),
        macho::MH_MAGIC_64 => {
            if n < 32 {
                return Ok(None);
            }
            (Endianness::Big, 32_u64)
        }
        macho::MH_CIGAM_64 => {
            if n < 32 {
                return Ok(None);
            }
            (Endianness::Little, 32_u64)
        }
        _ => return Ok(None),
    };

    let ncmds = endian.read_u32([hdr[16], hdr[17], hdr[18], hdr[19]]) as usize;
    let sizeofcmds = endian.read_u32([hdr[20], hdr[21], hdr[22], hdr[23]]) as usize;
    if ncmds == 0 || ncmds > MAX_LOAD_COMMANDS || sizeofcmds == 0 {
        return Ok(None);
    }
    let read_len = sizeofcmds.min(MAX_LOAD_COMMANDS_BYTES);
    let mut cmds = vec![0_u8; read_len];
    let Some(cmd_start) = base_offset.checked_add(header_size) else {
        return Ok(None);
    };
    reader.seek(SeekFrom::Start(cmd_start))?;
    let got = super::read_prefix(reader, &mut cmds)?;
    let buf = cmds.get(..got).unwrap_or_default();

    let mut pos = 0_usize;
    for _ in 0..ncmds {
        let Some(cmd_hdr) = buf.get(pos..pos.saturating_add(8)) else {
            break;
        };
        let cmd = endian.read_u32([cmd_hdr[0], cmd_hdr[1], cmd_hdr[2], cmd_hdr[3]]);
        let cmdsize = endian.read_u32([cmd_hdr[4], cmd_hdr[5], cmd_hdr[6], cmd_hdr[7]]) as usize;
        if cmdsize < 8 || pos.checked_add(cmdsize).is_none_or(|end| end > buf.len()) {
            break;
        }
        if cmd == macho::LC_UUID && cmdsize >= 24 {
            if let Some(uuid) = buf.get(pos + 8..pos + 24)
                && let Ok(bid) = BuildId::from_bytes(uuid)
            {
                return Ok(Some(bid));
            }
            return Ok(None);
        }
        pos += cmdsize;
    }
    Ok(None)
}
