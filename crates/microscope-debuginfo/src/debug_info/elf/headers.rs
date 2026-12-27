//! Header-only ELF inspection (`PT_LOAD`, build ID, `.gnu_debuglink`, section presence).
//!
//! `object::File::parse` eagerly reads the full `.symtab` and `.dynsym` sections
//! into `ReadCache` memory even when a caller only needs program headers, build ID,
//! or section names. On multi-hundred-MB libraries (such as `libtorch_cpu.so` or
//! `libLLVM.so`) that accounts for >70% of warm-cache page faults. The helpers
//! here parse only the ELF header, program headers, section header table, and
//! tiny note/link sections (~4 KiB total).

use object::read::elf::{FileHeader, ProgramHeader as _, SectionHeader as _};
use object::{Architecture, Endianness, ReadRef, elf};

/// Lightweight metadata extracted from an ELF file's headers without reading
/// `.symtab`, `.dynsym`, `.strtab`, or `.dynstr`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "ELF header section-presence flags parsed in one pass"
)]
pub struct ElfHeaderMeta {
    pub architecture: Architecture,
    pub is_executable_or_shared: bool,
    pub has_dwarf: bool,
    pub has_probes: bool,
    pub has_py_runtime: bool,
    pub has_gopclntab: bool,
    pub build_id: Option<Vec<u8>>,
    pub gnu_debuglink: Option<(Vec<u8>, u32)>,
}

/// Computes the load bias for a `PT_LOAD` mapping from ELF program headers alone,
/// without reading section headers or symbol tables.
///
/// Returns `None` if `data` is not an ELF file (so Mach-O callers fall back to
/// `object::File::parse`), `Some(Ok(bias))` on match, or `Some(Err(()))` if the
/// ELF file had no matching `PT_LOAD` segment or underflowed.
pub fn elf_load_bias<'data, R: ReadRef<'data>>(
    data: R,
    start: u64,
    file_offset: u64,
    executable: bool,
    page_mask: u64,
) -> Option<Result<u64, ()>> {
    let ident = data.read_bytes_at(0, 16).ok()?;
    if ident.get(..4) != Some(b"\x7fELF") {
        return None;
    }
    match ident.get(4).copied()? {
        elf::ELFCLASS64 => Some(load_bias_for::<elf::FileHeader64<Endianness>, _>(
            data,
            start,
            file_offset,
            executable,
            page_mask,
        )),
        elf::ELFCLASS32 => Some(load_bias_for::<elf::FileHeader32<Endianness>, _>(
            data,
            start,
            file_offset,
            executable,
            page_mask,
        )),
        _ => None,
    }
}

fn load_bias_for<'data, Elf: FileHeader<Endian = Endianness>, R: ReadRef<'data>>(
    data: R,
    start: u64,
    file_offset: u64,
    executable: bool,
    page_mask: u64,
) -> Result<u64, ()> {
    let header = Elf::parse(data).map_err(|_| ())?;
    let endian = header.endian().map_err(|_| ())?;
    let segments = header.program_headers(endian, data).map_err(|_| ())?;
    for segment in segments {
        if segment.p_type(endian) != elf::PT_LOAD {
            continue;
        }
        let p_offset: u64 = segment.p_offset(endian).into();
        if p_offset & page_mask != file_offset {
            continue;
        }
        let seg_exec = (segment.p_flags(endian) & elf::PF_X) != 0;
        if seg_exec != executable {
            continue;
        }
        let p_vaddr: u64 = segment.p_vaddr(endian).into();
        let image_start = p_vaddr & page_mask;
        return start.checked_sub(image_start).ok_or(());
    }
    Err(())
}

/// Parses ELF header, program headers, and section header table metadata without
/// touching `.symtab`, `.dynsym`, `.strtab`, or `.dynstr`.
///
/// Returns `None` if `data` is not a valid ELF file (e.g. Mach-O).
pub fn parse_elf_header_meta<'data, R: ReadRef<'data>>(data: R) -> Option<ElfHeaderMeta> {
    let ident = data.read_bytes_at(0, 16).ok()?;
    if ident.get(..4) != Some(b"\x7fELF") {
        return None;
    }
    match ident.get(4).copied()? {
        elf::ELFCLASS64 => parse_meta_for::<elf::FileHeader64<Endianness>, _>(data),
        elf::ELFCLASS32 => parse_meta_for::<elf::FileHeader32<Endianness>, _>(data),
        _ => None,
    }
}

fn find_gnu_build_id<Elf: FileHeader<Endian = Endianness>>(
    mut notes: object::read::elf::NoteIterator<'_, Elf>,
    endian: Endianness,
) -> Option<Vec<u8>> {
    while let Ok(Some(note)) = notes.next() {
        if note.name() == elf::ELF_NOTE_GNU && note.n_type(endian) == elf::NT_GNU_BUILD_ID {
            return Some(note.desc().to_vec());
        }
    }
    None
}

fn parse_meta_for<'data, Elf: FileHeader<Endian = Endianness>, R: ReadRef<'data>>(
    data: R,
) -> Option<ElfHeaderMeta> {
    let header = Elf::parse(data).ok()?;
    let endian = header.endian().ok()?;
    let architecture = match header.e_machine(endian) {
        elf::EM_X86_64 => Architecture::X86_64,
        elf::EM_AARCH64 => Architecture::Aarch64,
        elf::EM_386 => Architecture::I386,
        elf::EM_ARM => Architecture::Arm,
        elf::EM_RISCV => {
            if header.is_type_64() {
                Architecture::Riscv64
            } else {
                Architecture::Riscv32
            }
        }
        _ => Architecture::Unknown,
    };
    let e_type = header.e_type(endian);
    let is_executable_or_shared = e_type == elf::ET_EXEC || e_type == elf::ET_DYN;

    let mut has_dwarf = false;
    let mut has_probes = false;
    let mut has_py_runtime = false;
    let mut has_gopclntab = false;
    let mut build_id: Option<Vec<u8>> = None;
    let mut gnu_debuglink: Option<(Vec<u8>, u32)> = None;

    if let Ok(sections) = header.sections(endian, data) {
        for section in sections.iter() {
            let name = sections.section_name(endian, section).unwrap_or_default();
            let sh_type = section.sh_type(endian);
            let sh_size: u64 = section.sh_size(endian).into();

            if !has_dwarf
                && sh_type != elf::SHT_NOBITS
                && sh_size > 0
                && matches!(
                    name,
                    b".debug_info" | b"__debug_info" | b".zdebug_info" | b"__zdebug_info"
                )
            {
                has_dwarf = true;
            }
            if !has_probes && matches!(name, b"microscope_probe_control" | b"uscope_pctl") {
                has_probes = true;
            }
            if !has_py_runtime
                && sh_type != elf::SHT_NOBITS
                && sh_size > 0
                && matches!(name, b".PyRuntime" | b"PyRuntime")
            {
                has_py_runtime = true;
            }
            if !has_gopclntab
                && sh_type != elf::SHT_NOBITS
                && sh_size > 0
                && matches!(name, b".gopclntab" | b"__gopclntab")
            {
                has_gopclntab = true;
            }
            if build_id.is_none()
                && sh_type == elf::SHT_NOTE
                && let Ok(Some(notes)) = section.notes(endian, data)
            {
                build_id = find_gnu_build_id::<Elf>(notes, endian);
            }
            if gnu_debuglink.is_none()
                && name == b".gnu_debuglink"
                && let Ok(bytes) = section.data(endian, data)
            {
                gnu_debuglink = parse_gnu_debuglink(bytes, endian);
            }
        }
    }

    if build_id.is_none()
        && let Ok(segments) = header.program_headers(endian, data)
    {
        for segment in segments {
            if let Ok(Some(notes)) = segment.notes(endian, data) {
                build_id = find_gnu_build_id::<Elf>(notes, endian);
                if build_id.is_some() {
                    break;
                }
            }
        }
    }

    Some(ElfHeaderMeta {
        architecture,
        is_executable_or_shared,
        has_dwarf,
        has_probes,
        has_py_runtime,
        has_gopclntab,
        build_id,
        gnu_debuglink,
    })
}

fn parse_gnu_debuglink(bytes: &[u8], endian: Endianness) -> Option<(Vec<u8>, u32)> {
    let nul = bytes.iter().position(|&b| b == 0)?;
    let filename = bytes.get(..nul)?;
    let crc_offset = (nul + 1).next_multiple_of(4);
    let crc_bytes: [u8; 4] = bytes.get(crc_offset..crc_offset + 4)?.try_into().ok()?;
    let crc = match endian {
        Endianness::Little => u32::from_le_bytes(crc_bytes),
        Endianness::Big => u32::from_be_bytes(crc_bytes),
    };
    Some((filename.to_vec(), crc))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::path::Path;

    use object::{Object as _, ObjectSegment as _};

    use super::*;

    struct Counting<'a>(
        crate::debug_info::elf_file::PreadStream<'a>,
        &'a std::cell::Cell<usize>,
    );

    impl object::ReadCacheOps for Counting<'_> {
        fn len(&mut self) -> Result<u64, ()> {
            self.0.len()
        }
        fn seek(&mut self, pos: u64) -> Result<u64, ()> {
            self.0.seek(pos)
        }
        fn read(&mut self, buf: &mut [u8]) -> Result<usize, ()> {
            let n = self.0.read(buf)?;
            self.1.set(self.1.get() + n);
            Ok(n)
        }
        fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), ()> {
            self.0.read_exact(buf)?;
            self.1.set(self.1.get() + buf.len());
            Ok(())
        }
    }

    #[test]
    fn header_meta_and_load_bias_match_full_object_parse() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs/profile-stacks-gcc-o0");
        let path = if fixture.exists() {
            fixture
        } else {
            std::env::current_exe().expect("current_exe")
        };
        let bytes = std::fs::read(&path).expect("read fixture");
        let full = object::File::parse(bytes.as_slice()).expect("full parse");
        let meta = parse_elf_header_meta(bytes.as_slice()).expect("elf meta");

        assert_eq!(meta.architecture, full.architecture());
        assert_eq!(
            meta.build_id.as_deref(),
            full.build_id().ok().flatten(),
            "build_id mismatch"
        );
        assert_eq!(
            meta.gnu_debuglink.as_ref().map(|(n, c)| (n.as_slice(), *c)),
            full.gnu_debuglink().ok().flatten()
        );
        assert_eq!(
            meta.has_dwarf,
            crate::debug_info::separate::has_dwarf(&full)
        );
        assert!(!meta.has_probes);
        assert!(meta.is_executable_or_shared);

        let page_mask = !0xfff_u64;
        for seg in full.segments() {
            let (off, _) = seg.file_range();
            let file_offset = off & page_mask;
            let exec = matches!(
                seg.flags(),
                object::SegmentFlags::Elf { p_flags } if p_flags & elf::PF_X != 0
            );
            let mapped_start = 0x5555_5555_4000_u64 + (seg.address() & page_mask);
            // Match the exact first-segment lookup performed by `mapped_module_load_bias`
            // (two non-exec PT_LOAD segments can share a page-aligned file offset).
            let expected = full
                .segments()
                .find(|candidate| {
                    let (c_off, _) = candidate.file_range();
                    let c_exec = matches!(
                        candidate.flags(),
                        object::SegmentFlags::Elf { p_flags } if p_flags & elf::PF_X != 0
                    );
                    c_off & page_mask == file_offset && c_exec == exec
                })
                .and_then(|candidate| mapped_start.checked_sub(candidate.address() & page_mask))
                .ok_or(());
            let got = elf_load_bias(bytes.as_slice(), mapped_start, file_offset, exec, page_mask);
            assert_eq!(got, Some(expected));
        }

        // Verify header-only inspection does not read `.symtab` / `.strtab`:
        // reading a large Rust ELF binary touches only a small fraction of the file.
        let large_fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs/containers-rust-o2");
        let large_path = if large_fixture.exists() {
            large_fixture
        } else {
            std::env::current_exe().expect("current_exe")
        };
        let (file, len) = crate::debug_info::elf_file::open_checked(&large_path).expect("open");
        let bytes_read = std::cell::Cell::new(0usize);
        let cache = object::ReadCache::new(Counting(
            crate::debug_info::elf_file::PreadStream::new(&file, len),
            &bytes_read,
        ));
        let large_meta = parse_elf_header_meta(&cache).expect("large elf meta");
        assert!(large_meta.is_executable_or_shared);
        assert!(
            (bytes_read.get() as u64) < len / 10,
            "header-only parse read {} bytes of {len}-byte binary",
            bytes_read.get()
        );
    }
}
