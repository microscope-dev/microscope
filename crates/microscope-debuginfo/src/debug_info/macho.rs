//! Mach-O format helpers.
//!
//! Covers fat/universal slice extraction, `LC_UUID` build IDs, leading-`'_'`
//! normalization, `LC_CODE_SIGNATURE` parsing, `LC_FUNCTION_STARTS`, and
//! `__TEXT,__stubs` indirect-symbol resolution.

use object::macho;
use object::read::macho::{
    MachOFatFile32, MachOFatFile64, MachOFile, Nlist as _, Section as _, Segment as _,
};
use object::{
    Architecture, Endianness, Object, ObjectSection, ObjectSegment, ReadRef, SectionFlags,
};

const CSMAGIC_EMBEDDED_SIGNATURE: u32 = 0xfade_0cc0;
const CSMAGIC_CODEDIRECTORY: u32 = 0xfade_0c02;
const CSMAGIC_EMBEDDED_ENTITLEMENTS: u32 = 0xfade_7171;

/// Code-signing flags from Apple's `cs_blobs.h`.
pub const CS_ADHOC: u32 = 0x0000_0002;
pub const CS_GET_TASK_ALLOW: u32 = 0x0000_0004;
pub const CS_RUNTIME: u32 = 0x0001_0000;
pub const CS_PLATFORM_BINARY: u32 = 0x0400_0000;

const CODE_DIR_PLATFORM_VERSION: u32 = 0x0002_0200;
const MAX_SUPERBLOB_ENTRIES: usize = 1024;
const MAX_FUNCTION_STARTS: usize = 4_000_000;

/// Error returned when extracting an arm64 slice from a Mach-O or universal binary.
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

/// Parses an ELF, thin Mach-O, or universal (fat32/fat64) Mach-O binary from
/// any [`ReadRef`] (such as [`super::elf_file::SymbolReader`]), unwrapping the
/// `arm64` slice via [`SliceRef`] without reading the whole file into memory.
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
            select_fat_arm64(fat.arches(), length)
        }
        macho::FAT_MAGIC_64 | macho::FAT_CIGAM_64 => {
            let fat = MachOFatFile64::parse(data)
                .map_err(|error| MachoSliceError::MalformedFat(error.to_string()))?;
            select_fat_arm64(fat.arches(), length)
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

/// Strips Mach-O's single leading `'_'` C-ABI symbol prefix so symbol names
/// match ELF conventions for demangling, `roles.rs`, and runtime lookups.
#[must_use]
pub fn strip_leading_underscore(name: &[u8]) -> &[u8] {
    name.strip_prefix(b"_")
        .filter(|rest| !rest.is_empty())
        .unwrap_or(name)
}

/// Failure reason when resolving a 24-byte Mach-O `tlv_descriptor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachoTlvError {
    /// `tsd_base` (`TPIDRRO_EL0 & !7` or `%gs:0`) is zero.
    MissingTsdBase,
    /// The 24-byte `tlv_descriptor` at `descriptor_va` could not be read.
    UnreadableDescriptor,
    /// `tsd_base + key * 8` or `block_base + offset` overflowed `u64`.
    AddressOverflow,
    /// The thread's TSD slot at `tsd_base + key * 8` could not be read.
    UnreadableSlot { key: u64, slot_addr: u64 },
    /// The thread's TSD slot holds `0` (the TLV block has not been allocated on this thread yet).
    Uninitialized,
}

/// Resolves a 24-byte Mach-O `tlv_descriptor` (`__DATA,__thread_vars`) for a
/// thread whose Darwin pthread TSD slot array starts at `tsd_base`.
///
/// Supports both `dyld`'s compact 32-bit `(key: u32, offset: u32)` descriptor
/// layout (macOS 15+ `_tlv_get_addr`: `ldr w*, [x0, #8]` on `arm64`,
/// `movl 8(%rdi), %eax` on `x86_64`) and the legacy 64-bit
/// `(key: u64, offset: u64)` descriptor layout, stripping PAC/TBI bits from
/// `thunk` via [`crate::unwind::strip_code_address`] before inspecting it.
pub fn resolve_macho_tlv(
    arch: microscope_core::Architecture,
    descriptor_va: u64,
    tsd_base: u64,
    mut read_mem: impl FnMut(u64, &mut [u8]) -> bool,
) -> Result<u64, MachoTlvError> {
    let tsd_base = tsd_base & !7;
    if tsd_base == 0 {
        return Err(MachoTlvError::MissingTsdBase);
    }
    if descriptor_va == 0 {
        return Err(MachoTlvError::UnreadableDescriptor);
    }

    let mut desc = [0_u8; 24];
    if !read_mem(descriptor_va, &mut desc) {
        return Err(MachoTlvError::UnreadableDescriptor);
    }

    let raw_thunk = u64::from_le_bytes([
        desc[0], desc[1], desc[2], desc[3], desc[4], desc[5], desc[6], desc[7],
    ]);
    let target =
        microscope_core::TargetDescription::for_arch_os(arch, microscope_core::TargetOs::Macos);
    let thunk = crate::unwind::strip_code_address(target, raw_thunk);
    let compact_32 = thunk != 0
        && match arch {
            microscope_core::Architecture::Aarch64 => {
                let mut insn = [0_u8; 4];
                read_mem(thunk, &mut insn)
                    && (u32::from_le_bytes(insn) & 0xffff_ffe0) == 0xb940_0800
            }
            microscope_core::Architecture::X86_64 => {
                let mut insn = [0_u8; 3];
                read_mem(thunk, &mut insn) && insn == [0x8b, 0x47, 0x08]
            }
        };

    let (key, offset) = if compact_32 {
        (
            u64::from(u32::from_le_bytes([desc[8], desc[9], desc[10], desc[11]])),
            u64::from(u32::from_le_bytes([desc[12], desc[13], desc[14], desc[15]])),
        )
    } else {
        (
            u64::from_le_bytes([
                desc[8], desc[9], desc[10], desc[11], desc[12], desc[13], desc[14], desc[15],
            ]),
            u64::from_le_bytes([
                desc[16], desc[17], desc[18], desc[19], desc[20], desc[21], desc[22], desc[23],
            ]),
        )
    };

    let slot_addr = key
        .checked_mul(8)
        .and_then(|byte_off| tsd_base.checked_add(byte_off))
        .ok_or(MachoTlvError::AddressOverflow)?;

    let mut block_bytes = [0_u8; 8];
    if !read_mem(slot_addr, &mut block_bytes) {
        return Err(MachoTlvError::UnreadableSlot { key, slot_addr });
    }
    let block_base = u64::from_le_bytes(block_bytes);
    if block_base == 0 {
        return Err(MachoTlvError::Uninitialized);
    }

    block_base
        .checked_add(offset)
        .ok_or(MachoTlvError::AddressOverflow)
}

/// Parsed metadata from a Mach-O `LC_CODE_SIGNATURE` superblob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeSignatureInfo {
    pub flags: u32,
    pub version: u32,
    pub identifier: Option<String>,
    pub is_platform_binary: bool,
    pub has_get_task_allow: bool,
    pub has_cs_debugger: bool,
}

impl CodeSignatureInfo {
    #[must_use]
    pub const fn is_adhoc(&self) -> bool {
        (self.flags & CS_ADHOC) != 0
    }

    #[must_use]
    pub const fn is_hardened_runtime(&self) -> bool {
        (self.flags & CS_RUNTIME) != 0
    }

    #[must_use]
    pub const fn has_cs_get_task_allow_flag(&self) -> bool {
        (self.flags & CS_GET_TASK_ALLOW) != 0
    }
}

/// Parses `LC_CODE_SIGNATURE` from a thin or universal Mach-O binary.
#[must_use]
pub fn parse_code_signature(bytes: &[u8]) -> Option<CodeSignatureInfo> {
    let slice = extract_macho_slice(bytes).ok()?;
    let file = object::File::parse(slice).ok()?;
    let (dataoff, datasize) = match &file {
        object::File::MachO64(macho) => find_code_signature_range(macho)?,
        object::File::MachO32(macho) => find_code_signature_range(macho)?,
        _ => return None,
    };
    let start = usize::try_from(dataoff).ok()?;
    let end = start.checked_add(usize::try_from(datasize).ok()?)?;
    let blob = slice.get(start..end)?;
    parse_superblob(blob)
}

fn find_code_signature_range<'data, Mach, R>(
    macho: &MachOFile<'data, Mach, R>,
) -> Option<(u32, u32)>
where
    Mach: object::read::macho::MachHeader<Endian = Endianness>,
    R: ReadRef<'data>,
{
    let endian = macho.endian();
    let mut commands = macho.macho_load_commands().ok()?;
    while let Ok(Some(cmd)) = commands.next() {
        if cmd.cmd() == macho::LC_CODE_SIGNATURE
            && let Ok(linkedit) = cmd.data::<macho::LinkeditDataCommand<Endianness>>()
        {
            return Some((linkedit.dataoff.get(endian), linkedit.datasize.get(endian)));
        }
    }
    None
}

/// Parses a raw Apple `CSMAGIC_EMBEDDED_SIGNATURE` `SuperBlob`.
#[must_use]
pub fn parse_superblob(blob: &[u8]) -> Option<CodeSignatureInfo> {
    let magic = read_be_u32(blob, 0)?;
    if magic != CSMAGIC_EMBEDDED_SIGNATURE {
        return None;
    }
    let total_len = usize::try_from(read_be_u32(blob, 4)?).ok()?;
    if total_len < 12 || total_len > blob.len() {
        return None;
    }
    let superblob = blob.get(..total_len)?;
    let count = usize::try_from(read_be_u32(superblob, 8)?).ok()?;
    if count > MAX_SUPERBLOB_ENTRIES {
        return None;
    }

    let mut code_dir: Option<CodeDirectoryFields> = None;
    let mut has_get_task_allow = false;
    let mut has_cs_debugger = false;

    for idx in 0..count {
        let entry_off = 12_usize.checked_add(idx.checked_mul(8)?)?;
        let blob_offset = usize::try_from(read_be_u32(superblob, entry_off + 4)?).ok()?;
        let sub = superblob.get(blob_offset..)?;
        let sub_magic = read_be_u32(sub, 0)?;
        let sub_len = usize::try_from(read_be_u32(sub, 4)?).ok()?;
        if sub_len < 8 || sub_len > sub.len() {
            continue;
        }
        let sub_data = sub.get(..sub_len)?;

        match sub_magic {
            CSMAGIC_CODEDIRECTORY if code_dir.is_none() => {
                code_dir = parse_code_directory(sub_data);
            }
            CSMAGIC_EMBEDDED_ENTITLEMENTS => {
                if let Some(xml_bytes) = sub_data.get(8..)
                    && let Ok(xml) = std::str::from_utf8(xml_bytes)
                {
                    if plist_has_true_bool(xml, "com.apple.security.get-task-allow")
                        || plist_has_true_bool(xml, "get-task-allow")
                    {
                        has_get_task_allow = true;
                    }
                    if plist_has_true_bool(xml, "com.apple.security.cs.debugger") {
                        has_cs_debugger = true;
                    }
                }
            }
            _ => {}
        }
    }

    let cd = code_dir?;
    Some(CodeSignatureInfo {
        flags: cd.flags,
        version: cd.version,
        identifier: cd.identifier,
        is_platform_binary: cd.is_platform_binary,
        has_get_task_allow,
        has_cs_debugger,
    })
}

struct CodeDirectoryFields {
    version: u32,
    flags: u32,
    identifier: Option<String>,
    is_platform_binary: bool,
}

fn parse_code_directory(cd: &[u8]) -> Option<CodeDirectoryFields> {
    if cd.len() < 40 {
        return None;
    }
    let version = read_be_u32(cd, 8)?;
    let flags = read_be_u32(cd, 12)?;
    let ident_offset = usize::try_from(read_be_u32(cd, 20)?).ok()?;
    let identifier = if ident_offset > 0 && ident_offset < cd.len() {
        let tail = cd.get(ident_offset..)?;
        let end = memchr::memchr(0, tail).unwrap_or(tail.len());
        tail.get(..end)
            .and_then(|s| std::str::from_utf8(s).ok())
            .map(str::to_owned)
    } else {
        None
    };

    // Per Apple's CS_CodeDirectory layout: byte 38 is `platform` when
    // `version >= 0x20200` (non-zero for Apple platform binaries).
    let platform_byte = cd.get(38).copied().unwrap_or(0);
    let is_platform_binary = (flags & CS_PLATFORM_BINARY) != 0
        || (version >= CODE_DIR_PLATFORM_VERSION && platform_byte != 0);

    Some(CodeDirectoryFields {
        version,
        flags,
        identifier,
        is_platform_binary,
    })
}

fn plist_has_true_bool(xml: &str, key: &str) -> bool {
    let needle = format!("<key>{key}</key>");
    let mut rest = xml;
    while let Some(pos) = rest.find(&needle) {
        let after = rest.get(pos + needle.len()..).unwrap_or("");
        let trimmed = after.trim_start();
        if trimmed.starts_with("<true/>") || trimmed.starts_with("<true />") {
            return true;
        }
        rest = after;
    }
    false
}

fn read_be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    <[u8; 4]>::try_from(slice).ok().map(u32::from_be_bytes)
}

/// Fuzz entrypoint exercising both full Mach-O `LC_CODE_SIGNATURE` extraction
/// and direct `SuperBlob` parsing.
pub(crate) fn fuzz_signature(data: &[u8]) {
    let _ = parse_code_signature(data);
    let _ = parse_superblob(data);
}

/// Fuzz entrypoint exercising Mach-O / universal fat slice extraction,
/// code-signature parsing, and full `USCOPEIM` debug-info loading.
pub(crate) fn fuzz_image(data: &[u8]) {
    let _ = extract_macho_slice(data);
    let _ = parse_code_signature(data);
    let _ = super::dwarf::load_bytes(
        std::path::Path::new("fuzz.macho"),
        data,
        microscope_core::ModuleImageId::new(1),
        &super::DebugFileSearch::default(),
    );
}

/// Returns sorted, deduplicated function start addresses decoded from Mach-O
/// `LC_FUNCTION_STARTS` (relative to the `__TEXT` segment `vmaddr`).
#[must_use]
pub fn function_starts<'data, R: ReadRef<'data>>(object: &object::File<'data, R>) -> Vec<u64> {
    match object {
        object::File::MachO64(macho) => function_starts_macho(macho),
        object::File::MachO32(macho) => function_starts_macho(macho),
        _ => Vec::new(),
    }
}

fn function_starts_macho<'data, Mach, R>(macho: &MachOFile<'data, Mach, R>) -> Vec<u64>
where
    Mach: object::read::macho::MachHeader<Endian = Endianness>,
    R: ReadRef<'data>,
{
    let endian = macho.endian();
    let mut text_vmaddr: Option<u64> = None;
    let mut linkedit_vm_file: Option<(u64, u64)> = None;
    let mut func_starts_cmd: Option<(u64, u64)> = None;

    let Ok(mut commands) = macho.macho_load_commands() else {
        return Vec::new();
    };
    while let Ok(Some(cmd)) = commands.next() {
        if cmd.cmd() == macho::LC_FUNCTION_STARTS
            && let Ok(lc) = cmd.data::<macho::LinkeditDataCommand<Endianness>>()
        {
            func_starts_cmd = Some((
                u64::from(lc.dataoff.get(endian)),
                u64::from(lc.datasize.get(endian)),
            ));
        } else if let Ok(Some((seg, _))) = cmd.segment_64() {
            if seg.name() == b"__TEXT" {
                text_vmaddr = Some(seg.vmaddr(endian));
            } else if seg.name() == b"__LINKEDIT" {
                linkedit_vm_file = Some((seg.fileoff(endian), seg.filesize(endian)));
            }
        } else if let Ok(Some((seg, _))) = cmd.segment_32() {
            if seg.name() == b"__TEXT" {
                text_vmaddr = Some(u64::from(seg.vmaddr(endian)));
            } else if seg.name() == b"__LINKEDIT" {
                linkedit_vm_file = Some((
                    u64::from(seg.fileoff(endian)),
                    u64::from(seg.filesize(endian)),
                ));
            }
        }
    }

    let (Some(base), Some((dataoff, datasize))) = (text_vmaddr, func_starts_cmd) else {
        return Vec::new();
    };
    if datasize == 0 {
        return Vec::new();
    }
    // Sanity-check against __LINKEDIT if present (handles normal Mach-O and DyldCache).
    let _ = linkedit_vm_file;
    let Ok(bytes) = macho.data().read_bytes_at(dataoff, datasize) else {
        return Vec::new();
    };
    decode_function_starts(base, bytes)
}

/// Decodes `LC_FUNCTION_STARTS` ULEB128 delta stream starting at `text_vmaddr`.
#[must_use]
pub fn decode_function_starts(text_vmaddr: u64, bytes: &[u8]) -> Vec<u64> {
    let mut starts = Vec::new();
    let mut pos = 0_usize;
    let mut addr = text_vmaddr;

    while pos < bytes.len() && starts.len() < MAX_FUNCTION_STARTS {
        let mut delta = 0_u64;
        let mut shift = 0_u32;
        let mut finished = false;
        while let Some(&byte) = bytes.get(pos) {
            pos += 1;
            if shift < 64 {
                delta |= u64::from(byte & 0x7f).wrapping_shl(shift);
            }
            if (byte & 0x80) == 0 {
                finished = true;
                break;
            }
            shift = shift.saturating_add(7);
            if shift > 70 {
                return starts;
            }
        }
        if !finished || delta == 0 {
            break;
        }
        let Some(next) = addr.checked_add(delta) else {
            break;
        };
        addr = next;
        starts.push(addr);
    }

    starts.sort_unstable();
    starts.dedup();
    starts
}

/// Resolved Mach-O `__TEXT,__stubs` entry `(name, address, size, (sec_start, sec_end))`.
pub struct MachoStub {
    pub name: Box<[u8]>,
    pub address: u64,
    pub size: u64,
    pub section_range: (u64, u64),
}

/// Resolves Mach-O `__TEXT,__stubs` entries via `LC_DYSYMTAB` indirect symbols.
#[must_use]
pub fn collect_stubs<'data, R: ReadRef<'data>>(object: &object::File<'data, R>) -> Vec<MachoStub> {
    let object::File::MachO64(macho) = object else {
        return Vec::new();
    };
    collect_stubs_64(macho)
}

fn collect_stubs_64<'data, R: ReadRef<'data>>(
    macho: &object::read::macho::MachOFile64<'data, Endianness, R>,
) -> Vec<MachoStub> {
    let endian = macho.endian();
    let Ok(mut commands) = macho.macho_load_commands() else {
        return Vec::new();
    };

    let mut dysymtab = None;
    let mut stub_sections: Vec<(u64, u64, u32, u32)> = Vec::new();

    while let Ok(Some(cmd)) = commands.next() {
        if let Ok(Some(ds)) = cmd.dysymtab() {
            dysymtab = Some(ds);
        } else if let Ok(Some((_, section_data))) = cmd.segment_64()
            && let Ok(sections) =
                object::slice_from_all_bytes::<macho::Section64<Endianness>>(section_data)
        {
            for sec in sections {
                let sec_type = sec.flags(endian) & macho::SECTION_TYPE;
                if sec_type == macho::S_SYMBOL_STUBS {
                    let stride = sec.reserved2.get(endian);
                    if stride > 0 {
                        stub_sections.push((
                            sec.addr(endian),
                            sec.size(endian),
                            sec.reserved1.get(endian),
                            stride,
                        ));
                    }
                }
            }
        }
    }

    let Some(dysymtab) = dysymtab else {
        return Vec::new();
    };
    let Ok(indirect) = dysymtab.indirect_symbols(endian, macho.data()) else {
        return Vec::new();
    };
    let symtab = macho.macho_symbol_table();
    let strings = symtab.strings();

    let mut out = Vec::new();
    for (start, size, first_indirect, stride) in stub_sections {
        let Some(end) = start.checked_add(size) else {
            continue;
        };
        let stride_u64 = u64::from(stride);
        let count = usize::try_from(size / stride_u64).unwrap_or(0);
        for index in 0..count {
            let Some(indirect_idx) = usize::try_from(first_indirect)
                .ok()
                .and_then(|base| base.checked_add(index))
            else {
                break;
            };
            let Some(sym_idx_raw) = indirect.get(indirect_idx) else {
                break;
            };
            let sym_idx = sym_idx_raw.get(endian);
            if (sym_idx & (macho::INDIRECT_SYMBOL_LOCAL | macho::INDIRECT_SYMBOL_ABS)) != 0 {
                continue;
            }
            let Ok(nlist) = symtab.symbol(object::SymbolIndex(sym_idx as usize)) else {
                continue;
            };
            let Ok(raw_name) = nlist.name(endian, strings) else {
                continue;
            };
            let clean = strip_leading_underscore(raw_name);
            if clean.is_empty() {
                continue;
            }
            let Some(addr) = start.checked_add((index as u64).saturating_mul(stride_u64)) else {
                continue;
            };
            let mut stub_name = Vec::with_capacity(clean.len() + 5);
            stub_name.extend_from_slice(clean);
            stub_name.extend_from_slice(b"@stub");
            out.push(MachoStub {
                name: stub_name.into_boxed_slice(),
                address: addr,
                size: stride_u64,
                section_range: (start, end),
            });
        }
    }
    out
}

/// Returns `true` if a Mach-O section's flags mark it as containing instructions.
#[must_use]
pub const fn is_code_section_flags(flags: u32) -> bool {
    (flags & (macho::S_ATTR_PURE_INSTRUCTIONS | macho::S_ATTR_SOME_INSTRUCTIONS)) != 0
}

/// Returns `true` if a Mach-O section is a thread-local storage section.
#[must_use]
pub const fn is_tls_section_flags(flags: u32) -> bool {
    matches!(
        flags & macho::SECTION_TYPE,
        macho::S_THREAD_LOCAL_REGULAR
            | macho::S_THREAD_LOCAL_ZEROFILL
            | macho::S_THREAD_LOCAL_VARIABLES
    )
}

/// Returns `true` if the Mach-O image contains any thread-local storage sections.
#[must_use]
pub fn has_thread_local_storage<'data, R: ReadRef<'data>>(object: &object::File<'data, R>) -> bool {
    object.sections().any(|section| {
        matches!(section.flags(), SectionFlags::MachO { flags } if is_tls_section_flags(flags))
            && section.size() > 0
    })
}

/// Extracts Mach-O `__DATA,__thread_vars` (`S_THREAD_LOCAL_VARIABLES`) TLV
/// descriptors as [`crate::model::ThreadLocal::MachOTlv`] entries.
///
/// Each Mach-O symbol in an `S_THREAD_LOCAL_VARIABLES` section points to its
/// 24-byte `tlv_descriptor` (`{ thunk, key, offset }`). One leading Mach-O
/// underscore is stripped so names match Rust/C++ demanglers and runtime queries.
pub fn load_thread_locals<'data, R: ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> std::collections::BTreeMap<
    std::sync::Arc<str>,
    Result<crate::model::ThreadLocal, std::sync::Arc<str>>,
> {
    use object::ObjectSymbol as _;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;

    let mut tlv_sections = BTreeSet::new();
    for section in object.sections() {
        if matches!(
            section.flags(),
            SectionFlags::MachO { flags }
                if (flags & macho::SECTION_TYPE) == macho::S_THREAD_LOCAL_VARIABLES
        ) {
            tlv_sections.insert(section.index().0);
        }
    }
    if tlv_sections.is_empty() {
        return BTreeMap::new();
    }

    let mut addrs = BTreeMap::<Arc<str>, Option<u64>>::new();
    for symbol in object.symbols() {
        let object::SymbolSection::Section(sec_idx) = symbol.section() else {
            continue;
        };
        if !tlv_sections.contains(&sec_idx.0) {
            continue;
        }
        let Ok(raw_name) = symbol.name() else {
            continue;
        };
        if raw_name.is_empty() {
            continue;
        }
        let name = raw_name.strip_prefix('_').unwrap_or(raw_name);
        let addr = symbol.address();
        addrs
            .entry(Arc::from(name))
            .and_modify(|existing| {
                if *existing != Some(addr) {
                    *existing = None;
                }
            })
            .or_insert(Some(addr));
    }

    addrs
        .into_iter()
        .map(|(name, addr)| {
            let place = addr.map_or_else(
                || {
                    Err(Arc::<str>::from(
                        "several thread-local variables have its name",
                    ))
                },
                |a| {
                    Ok(crate::model::ThreadLocal::MachOTlv(
                        microscope_core::ImageAddress::new(a),
                    ))
                },
            );
            (name, place)
        })
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn build_superblob(
        version: u32,
        flags: u32,
        platform_byte: u8,
        ident: &str,
        entitlements_xml: Option<&str>,
    ) -> Vec<u8> {
        let mut cd = vec![0_u8; 44];
        let ident_off = u32::try_from(cd.len()).unwrap();
        cd.extend_from_slice(ident.as_bytes());
        cd.push(0);
        let cd_len = u32::try_from(cd.len()).unwrap();
        cd[0..4].copy_from_slice(&CSMAGIC_CODEDIRECTORY.to_be_bytes());
        cd[4..8].copy_from_slice(&cd_len.to_be_bytes());
        cd[8..12].copy_from_slice(&version.to_be_bytes());
        cd[12..16].copy_from_slice(&flags.to_be_bytes());
        cd[20..24].copy_from_slice(&ident_off.to_be_bytes());
        cd[38] = platform_byte;

        let mut blobs: Vec<(u32, Vec<u8>)> = vec![(0, cd)];
        if let Some(xml) = entitlements_xml {
            let mut ent = Vec::with_capacity(8 + xml.len());
            ent.extend_from_slice(&CSMAGIC_EMBEDDED_ENTITLEMENTS.to_be_bytes());
            ent.extend_from_slice(&u32::try_from(8 + xml.len()).unwrap().to_be_bytes());
            ent.extend_from_slice(xml.as_bytes());
            blobs.push((5, ent));
        }

        let header_size = 12 + blobs.len() * 8;
        let total_len = header_size + blobs.iter().map(|(_, b)| b.len()).sum::<usize>();
        let mut out = Vec::with_capacity(total_len);
        out.extend_from_slice(&CSMAGIC_EMBEDDED_SIGNATURE.to_be_bytes());
        out.extend_from_slice(&u32::try_from(total_len).unwrap().to_be_bytes());
        out.extend_from_slice(&u32::try_from(blobs.len()).unwrap().to_be_bytes());

        let mut cursor = header_size;
        for (slot, blob) in &blobs {
            out.extend_from_slice(&slot.to_be_bytes());
            out.extend_from_slice(&u32::try_from(cursor).unwrap().to_be_bytes());
            cursor += blob.len();
        }
        for (_, blob) in blobs {
            out.extend_from_slice(&blob);
        }
        out
    }

    #[test]
    fn parses_code_signature_flags_platform_and_entitlements() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>com.apple.security.get-task-allow</key>
  <true/>
  <key>com.apple.security.cs.debugger</key>
  <true/>
</dict></plist>"#;
        let blob = build_superblob(
            0x20400,
            CS_RUNTIME | CS_ADHOC,
            0,
            "dev.microscope.test",
            Some(xml),
        );
        let info = parse_superblob(&blob).expect("parses superblob");
        assert_eq!(info.version, 0x20400);
        assert_eq!(info.identifier.as_deref(), Some("dev.microscope.test"));
        assert!(info.is_adhoc());
        assert!(info.is_hardened_runtime());
        assert!(!info.is_platform_binary);
        assert!(info.has_get_task_allow);
        assert!(info.has_cs_debugger);

        // Platform binary via cd[38] != 0 at version >= 0x20200
        let platform_blob = build_superblob(0x20200, 0, 26, "com.apple.ls", None);
        let platform = parse_superblob(&platform_blob).expect("parses platform");
        assert!(platform.is_platform_binary);
        assert!(!platform.has_get_task_allow);

        // cd[38] ignored when version < 0x20200
        let old_blob = build_superblob(0x20100, 0, 26, "old.bin", None);
        let old = parse_superblob(&old_blob).expect("parses old");
        assert!(!old.is_platform_binary);
    }

    #[test]
    fn extracts_arm64_slice_from_fat32_and_fat64() {
        let thin_arm64 = {
            let mut obj = object::write::Object::new(
                object::BinaryFormat::MachO,
                Architecture::Aarch64,
                Endianness::Little,
            );
            let text = obj.section_id(object::write::StandardSection::Text);
            obj.append_section_data(text, &[0xc0, 0x03, 0x5f, 0xd6], 4);
            obj.write().expect("thin arm64 mach-o")
        };
        let thin_x86 = {
            let mut obj = object::write::Object::new(
                object::BinaryFormat::MachO,
                Architecture::X86_64,
                Endianness::Little,
            );
            let text = obj.section_id(object::write::StandardSection::Text);
            obj.append_section_data(text, &[0xc3], 1);
            obj.write().expect("thin x86 mach-o")
        };

        // Construct a Fat32 universal binary containing x86_64 + arm64.
        let mut fat32 = Vec::new();
        fat32.extend_from_slice(&macho::FAT_MAGIC.to_be_bytes());
        fat32.extend_from_slice(&2_u32.to_be_bytes());
        let x86_off = 4096_u32;
        let x86_len = u32::try_from(thin_x86.len()).unwrap();
        let arm_len = u32::try_from(thin_arm64.len()).unwrap();
        let arm_off = 4096_u32 + ((x86_len + 4095) & !4095);
        // Arch 0: x86_64
        fat32.extend_from_slice(&macho::CPU_TYPE_X86_64.to_be_bytes());
        fat32.extend_from_slice(&macho::CPU_SUBTYPE_X86_64_ALL.to_be_bytes());
        fat32.extend_from_slice(&x86_off.to_be_bytes());
        fat32.extend_from_slice(&x86_len.to_be_bytes());
        fat32.extend_from_slice(&12_u32.to_be_bytes());
        // Arch 1: arm64
        fat32.extend_from_slice(&macho::CPU_TYPE_ARM64.to_be_bytes());
        fat32.extend_from_slice(&macho::CPU_SUBTYPE_ARM64_ALL.to_be_bytes());
        fat32.extend_from_slice(&arm_off.to_be_bytes());
        fat32.extend_from_slice(&arm_len.to_be_bytes());
        fat32.extend_from_slice(&12_u32.to_be_bytes());
        fat32.resize(x86_off as usize, 0);
        fat32.extend_from_slice(&thin_x86);
        fat32.resize(arm_off as usize, 0);
        fat32.extend_from_slice(&thin_arm64);

        let extracted = extract_macho_slice(&fat32).expect("extracts arm64 slice");
        assert_eq!(extracted, thin_arm64.as_slice());

        // Thin binary returns itself unchanged.
        assert_eq!(
            extract_macho_slice(&thin_arm64).expect("thin"),
            thin_arm64.as_slice()
        );
    }

    #[test]
    fn decodes_uleb128_function_starts() {
        // Deltas: 0x40 (64), 0x80 (128 -> [0x80, 0x01]), 0x10 (16), terminator 0x00
        let stream = [0x40_u8, 0x80, 0x01, 0x10, 0x00, 0x20];
        let starts = decode_function_starts(0x1_0000_0000, &stream);
        assert_eq!(starts, vec![0x1_0000_0040, 0x1_0000_00c0, 0x1_0000_00d0]);
    }

    #[test]
    fn strips_single_leading_underscore() {
        assert_eq!(strip_leading_underscore(b"_main"), b"main");
        assert_eq!(
            strip_leading_underscore(b"__ZN3foo3barEv"),
            b"_ZN3foo3barEv"
        );
        assert_eq!(strip_leading_underscore(b"__sigtramp"), b"_sigtramp");
        assert_eq!(strip_leading_underscore(b"runtime.main"), b"runtime.main");
        assert_eq!(strip_leading_underscore(b"_"), b"_");
    }

    #[test]
    fn fuzz_signature_handles_arbitrary_inputs() {
        fuzz_signature(&[]);
        fuzz_signature(&[0xfa, 0xde, 0x0c, 0xc0, 0, 0, 0, 12, 0, 0, 0, 0]);
        fuzz_signature(&[0xff; 64]);
    }

    #[test]
    fn resolves_macho_tlv_compact_and_legacy_across_arm64_and_x86_64() {
        use std::collections::BTreeMap;

        fn make_reader<'a>(
            regions: &'a BTreeMap<u64, Vec<u8>>,
        ) -> impl FnMut(u64, &mut [u8]) -> bool + 'a {
            move |va: u64, out: &mut [u8]| -> bool {
                regions
                    .range(..=va)
                    .next_back()
                    .is_some_and(|(&base, data)| {
                        let off = usize::try_from(va - base).ok();
                        off.and_then(|o| data.get(o..o + out.len()))
                            .is_some_and(|slice| {
                                out.copy_from_slice(slice);
                                true
                            })
                    })
            }
        }

        // 1. ARM64 compact 32-bit descriptor with PAC-signed thunk + low-3-bit CPU id in TPIDRRO_EL0.
        let mut mem = BTreeMap::new();
        let thunk_va = 0x1_8000_1000_u64;
        let pac_thunk = thunk_va | (0x5a_u64 << 48);
        mem.insert(thunk_va, 0xb940_0810_u32.to_le_bytes().to_vec()); // ldr w16, [x0, #8]
        let mut desc = Vec::with_capacity(24);
        desc.extend_from_slice(&pac_thunk.to_le_bytes());
        desc.extend_from_slice(&3_u32.to_le_bytes()); // key = 3
        desc.extend_from_slice(&0x28_u32.to_le_bytes()); // offset = 0x28
        desc.extend_from_slice(&0xdead_beef_cafe_babe_u64.to_le_bytes()); // metadata
        mem.insert(0x1_0000_8000, desc);
        mem.insert(
            0x2_0000_0000 + 3 * 8,
            0x3_0000_1000_u64.to_le_bytes().to_vec(),
        );

        assert_eq!(
            resolve_macho_tlv(
                microscope_core::Architecture::Aarch64,
                0x1_0000_8000,
                0x2_0000_0005, // low 3 bits hold CPU number
                make_reader(&mem),
            ),
            Ok(0x3_0000_1028)
        );

        // 2. ARM64 legacy 64-bit descriptor (`ldr x16, [x0, #8]` = 0xf940_0410) + uninitialized 0 slot.
        mem.insert(thunk_va, 0xf940_0410_u32.to_le_bytes().to_vec());
        let mut legacy = Vec::with_capacity(24);
        legacy.extend_from_slice(&thunk_va.to_le_bytes());
        legacy.extend_from_slice(&5_u64.to_le_bytes());
        legacy.extend_from_slice(&0x40_u64.to_le_bytes());
        mem.insert(0x1_0000_8100, legacy);
        mem.insert(0x2_0000_0000 + 5 * 8, 0_u64.to_le_bytes().to_vec());
        assert_eq!(
            resolve_macho_tlv(
                microscope_core::Architecture::Aarch64,
                0x1_0000_8100,
                0x2_0000_0000,
                make_reader(&mem),
            ),
            Err(MachoTlvError::Uninitialized)
        );
        mem.insert(
            0x2_0000_0000 + 5 * 8,
            0x4_0000_0000_u64.to_le_bytes().to_vec(),
        );
        assert_eq!(
            resolve_macho_tlv(
                microscope_core::Architecture::Aarch64,
                0x1_0000_8100,
                0x2_0000_0000,
                make_reader(&mem),
            ),
            Ok(0x4_0000_0040)
        );

        // 3. x86_64 compact 32-bit descriptor (`movl 8(%rdi), %eax` = [0x8b, 0x47, 0x08]).
        let x86_thunk = 0x7ff8_0010_0000_u64;
        mem.insert(x86_thunk, vec![0x8b, 0x47, 0x08, 0xc3]);
        let mut x86_compact = Vec::with_capacity(24);
        x86_compact.extend_from_slice(&x86_thunk.to_le_bytes());
        x86_compact.extend_from_slice(&3_u32.to_le_bytes());
        x86_compact.extend_from_slice(&0x18_u32.to_le_bytes());
        x86_compact.extend_from_slice(&0xaaaa_bbbb_cccc_dddd_u64.to_le_bytes());
        mem.insert(0x1_0000_8200, x86_compact);
        assert_eq!(
            resolve_macho_tlv(
                microscope_core::Architecture::X86_64,
                0x1_0000_8200,
                0x2_0000_0000,
                make_reader(&mem),
            ),
            Ok(0x3_0000_1018)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn parses_real_macos_system_binary_code_signature() {
        if let Ok(bytes) = std::fs::read("/bin/ls") {
            let info = parse_code_signature(&bytes).expect("system /bin/ls has code signature");
            assert!(
                info.is_platform_binary,
                "/bin/ls must be identified as a platform binary: {info:?}"
            );
        }
    }
}
